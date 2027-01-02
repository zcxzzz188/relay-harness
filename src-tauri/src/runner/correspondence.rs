//! In-memory correspondence. Only durable transitions consume message IDs.
use super::staging::Staging;
use super::*;
use crate::models::{EmailTakeover, MailNotice, MailNoticeKind, MessageSendMode};
use dispatch_fallback::{
    ids, Draft, Interpretation, MailBusinessAction as Action, MailDispatchCoordinator,
    MailExecutionRequest, Outcome, SemanticMode, Slot,
};
use sha2::{Digest, Sha256};
use crate::config::{DeferredMail, MailBaseline, MailDisposition::{self, *}};
use mail::{FailedDispatchEmail as Source, RoutedDispatchEmail as Route};

#[derive(Clone)]
pub(super) struct Pending {
    draft: Draft,
    submission_token: Option<String>,
}
#[derive(Clone)]
pub(super) struct BlockedMail {
    pub(super) bound_chain_key: String,
    pub(super) mail: mail::FailedDispatchEmail,
}
impl PersistedState {
    fn settle_chain(&mut self, chain: &[String], receipt: &str) {
        for n in self
            .mail_notices
            .iter()
            .filter(|n| chain.contains(&n.chain_key))
        {
            if let Some(session) = self.sessions.iter_mut().find(|s| s.id == n.session_id) {
                let now = now_str();
                session.updated_at = now.clone();
                session.messages.push(ChatMessage {
                    id: next_message_id(),
                    sender: ChatSender::Muse,
                    content: format!("{} · {receipt}", n.task_label),
                    timestamp: now,
                    task_id: None,
                    attachments: vec![],
                    is_status: true,
                    process_events: vec![],
                    process_duration_secs: None,
                    is_queued: false,
                    turn_meta: None,
                });
            }
        }
        self.deferred_mail.retain(|id, _| !chain.contains(id));
        self.settled_note_chains
            .retain(|_, key| !chain.contains(key));
        self.mail_notices.retain(|n| !chain.contains(&n.chain_key));
    }
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Link<'a> {
    Draft(&'a str),
    Batch(usize, usize),
    Unclear,
}

fn context_hash(m: &Source) -> String {
    let mut digest = Sha256::new();
    digest.update(serde_json::to_vec(&(&m.sender, &m.subject, &m.reply_to, &m.in_reply_to,
        &m.references, &m.raw_body, &m.quotes, m.uncertain_origin)).unwrap());
    for a in &m.raw_attachments {
        digest.update(serde_json::to_vec(&(&a.file_name, &a.mime_type, a.data.len())).unwrap());
        digest.update(&a.data);
    }
    format!("{:x}", digest.finalize())
}

impl SharedInner {
    fn hold(&mut self, m: &Source, key: &str, disposition: MailDisposition, error: &str,
        save: impl FnOnce(&PersistedState) -> Result<(),String>) -> Result<(),String> {
        // An offline note is independent of a locally parsed dispatch or correction.
        let key = if matches!(disposition, DeferredOffline | LegacyUnverified)
            && self.active(key).is_some_and(|p| p.draft.request.fallback_audit.is_none())
        { &m.email_id } else { key };
        let action = match disposition {
            LegacyUnverified => "升级前来信待核对，请回复原信续办或重发。",
            DeferredOffline => "邮件语义已关闭，请开启后回复原信续办或重发。",
            DeferredTechnical => "本次未能理解，完整取信并核对变更后再试。",
            DeferredQuota => "Gemini 订阅暂停，恢复后请关闭再开启所用的语义功能。",
        };
        let summary = format!("邮件暂留 · 未执行 · {}\n{action}\n{error}", m.subject);
        let label = self.persisted.mail_notices.iter().find(|n|n.chain_key == key)
            .map(|n|n.task_label.clone()).unwrap_or_else(||m.subject.clone());
        let n = mail_notice(self, &m.email_id, &m.email_id, label, MailNoticeKind::Clarify, summary);
        let record = DeferredMail {
            account: self.config.gmail_account.trim().to_lowercase(), sender: m.sender.clone(),
            subject: m.subject.clone(), bound_key: key.to_owned(), disposition,
            aliases: ids(m), context_hash: context_hash(m),
        };
        if self.persisted.deferred_mail.get(&m.email_id) != Some(&record)
            || !self.persisted.mail_notices.iter().any(|old| old.id == n.id && old.token == n.token) {
            let mut db = self.persisted.clone();
            db.deferred_mail.insert(m.email_id.clone(), record);
            db.store_notice(&n);
            save(&db)?;
            self.persisted = db;
        }
        self.block(key, m.clone());
        Ok(())
    }

    fn known_dispatch(&self, id: &str) -> bool {
        self.persisted.tasks.iter().any(|r| {
            r.batches.iter().any(|b| b.owns(None, id))
                || r.paused_state.as_ref().is_some_and(|p| p.task.email_id == id)
                || r.pending_done.as_ref().and_then(|p| p.dispatch_email_id.as_deref()) == Some(id)
        }) || self.persisted.sent_done_tasks.values().any(|s| s.dispatch_email_id.as_deref() == Some(id))
    }

    fn begin_poll(&mut self, out: &mut mail::PollOutcome,
        save: impl Copy + Fn(&PersistedState) -> Result<(),String>) -> Result<HashSet<String>,String> {
        if self.config.gmail_account.trim().to_lowercase() != out.account {
            return Err("取信期间邮箱已变更，等待新邮箱轮询".into());
        }
        let mut base = self.persisted.mail_baseline.clone()
            .filter(|b| b.account == out.account && b.uid_validity == out.uid_validity)
            .unwrap_or_else(|| MailBaseline { account: out.account.clone(), uid_validity: out.uid_validity,
                initial_max_uid: out.max_uid, established_at: now_str(), incomplete_uids: vec![] });
        base.incomplete_uids = out.incomplete_uids.iter().map(|v| v.uid).collect();
        if self.persisted.mail_baseline.as_ref() != Some(&base) {
            let mut db = self.persisted.clone();
            db.mail_baseline = Some(base);
            save(&db)?;
            self.persisted = db;
        }
        // Only this fetch can prove that the original and its attachments still exist.
        self.blocked_mails.clear();
        self.suppressed_technical_email_ids.clear();
        // Reserve explicit numbers first, including later messages in this fetch.
        let mut occupied = HashSet::new();
        if out.emails.iter().filter_map(Route::source).any(|m| mail::unnumbered_dispatch(&m.subject)) {
            occupied.extend(self.persisted.tasks.iter().map(|r| r.task_id.to_ascii_uppercase()));
            occupied.extend(self.persisted.sent_done_tasks.values().map(|r| r.task_id.to_ascii_uppercase()));
            occupied.extend(self.pending_mail.iter().map(|p| p.draft.request.task.task_id.to_ascii_uppercase()));
            occupied.extend(out.emails.iter().filter_map(Route::source)
                .filter_map(|m| crate::parser::parse_dispatch_subject(&m.subject))
                .map(|id| id.to_ascii_uppercase()));
        }
        let mut routes = Vec::new();
        for mut route in std::mem::take(&mut out.emails) {
            let m = match &mut route {
                Route::Protocol(m) | Route::Incoming(m) | Route::FastControl { mail:m, .. } => m,
                _ => continue,
            };
            let old = self.persisted.deferred_mail.get(&m.email_id);
            let mut aliases = old.map(|r|r.aliases.clone()).unwrap_or_default();
            aliases.extend(out.aliases.iter().filter(|(id,_)|id==&m.email_id).map(|(_,v)|v.clone()));
            for id in aliases {
                if id != m.uid_key && id != m.email_id && !m.supplemented_ids.contains(&id) {
                    m.supplemented_ids.push(id);
                }
            }
            if self.known_dispatch(&m.email_id) || self.persisted.cancelled_email_ids.contains(&m.email_id) {
                let seen = ids(m);
                let cancel = if self.persisted.cancelled_email_ids.contains(&m.email_id) { seen.clone() } else { vec![] };
                self.record_seen_ids(seen, cancel, HashMap::new(), save)?;
                continue;
            }
            let mut restored_key = None;
            if let Some(old) = old {
                if old.account != out.account || old.context_hash != context_hash(m) {
                    out.warnings.push(format!("{} 原信或附件不一致，保持暂留",m.email_id));
                    continue;
                }
                restored_key = Some(old.bound_key.clone());
                if let Some(uid) = old.aliases.iter().find(|s|s.starts_with("uid:")) {
                    if uid != &m.uid_key && m.email_id != m.uid_key {
                        if crate::parser::parse_dispatch_subject(&m.subject).is_none()
                            && m.task_id == mail::generated_id(&m.uid_key) {
                            m.task_id = mail::generated_id(uid);
                        }
                        m.supplemented_ids.retain(|v| v != uid);
                        m.supplemented_ids.push(std::mem::replace(&mut m.uid_key, uid.clone()));
                    }
                }
                if old.aliases != ids(m) {
                    let mut db = self.persisted.clone();
                    db.deferred_mail.get_mut(&m.email_id).unwrap().aliases = ids(m);
                    save(&db)?;
                    self.persisted = db;
                }
            }
            if mail::unnumbered_dispatch(&m.subject) {
                // Keep the M<UIDVALIDITY>-<UID> syntax recognized by replies and titles.
                // A leading zero cannot consume a future IMAP UID.
                while !occupied.insert(m.task_id.clone()) {
                    m.task_id.insert(1, '0');
                }
            }
            if let Some(key) = restored_key {
                self.block(&key, m.clone());
            }
            routes.push(route);
        }
        // A re-delivered original can have a higher UID than its own replies.
        // Match headerless replies only to earlier mail, using the restored UID.
        routes.sort_by_key(|r| r.source().unwrap().uid_key.rsplit(':').next().and_then(|v| v.parse::<u32>().ok()));
        let mut referenced = HashSet::new();
        let mut reply_subjects = HashSet::new();
        for m in routes.iter().rev().filter_map(Route::source) {
            referenced.extend(m.in_reply_to.iter().chain(&m.references).cloned());
            let subject = crate::parser::normalize_reply_subject(&m.subject);
            if subject.is_empty() || m.sender.is_empty() { continue; }
            let key = (m.sender.to_ascii_lowercase(), subject);
            if reply_subjects.contains(&key) {
                referenced.insert(m.email_id.clone());
            }
            if m.in_reply_to.is_empty() && m.references.is_empty() && subject != m.subject.trim()
                && !dispatch_fallback::has_mode_goal(&m.raw_body) {
                reply_subjects.insert(key);
            }
        }
        // Stable sort keeps UID order within each group.
        routes.sort_by_cached_key(|r| {
            let m = r.source().unwrap();
            !m.references.is_empty() || !m.in_reply_to.is_empty() || referenced.contains(&m.email_id)
                || crate::parser::normalize_reply_subject(&m.subject) != m.subject.trim()
                || self.previous_key(m).is_some() || self.persisted.deferred_mail.contains_key(&m.email_id)
                || !matches!(MailDispatchCoordinator::local(r.clone(), None, &related_states(self,m,None),
                    SemanticMode::Disabled).outcome, Outcome::Work(d) if d.pending_slot.is_none())
        });
        out.emails = routes;
        Ok(referenced)
    }

    fn poll_prior(&self, m: &Source) -> Option<Draft> {
        let key = self.previous_key(m)?;
        if let Some(p) = self.active(key) { return Some(p.draft.clone()); }
        let b = self.blocked_mails.iter().find(|b| b.mail.email_id == key)?;
        let mut draft = Draft::unresolved(b.mail.clone());
        draft.pending_slot = Some(Slot::Steps);
        draft.request.task.task_id = b.mail.task_id.clone();
        draft.request.task.raw_attachments = b.mail.raw_attachments.clone();
        Some(draft)
    }

    fn poll_ready(&self, m: &Source, mode: SemanticMode, complete: bool, paused: bool) -> bool {
        if self.persisted.processed_email_ids.contains(&m.email_id)
            || self.reported_failed_email_ids.contains(&m.email_id)
            || self.in_flight_email_ids.contains(&m.email_id) { return false; }
        if let Some(record) = self.persisted.deferred_mail.get(&m.email_id) {
            if matches!(record.disposition, DeferredOffline | LegacyUnverified) || !complete
                || mode != SemanticMode::Online || paused
                || !self.blocked_mails.iter().any(|b|b.mail.email_id == m.email_id) { return false; }
        }
        true
    }

    #[cfg(test)]
    pub(super) fn retry_pending(&self, key: &str) -> bool {
        self.pending_mail.iter().any(|p| {
            p.draft.chain_key == key
                && p.submission_token.is_none()
                && p.draft.pending_slot == Some(Slot::Retry)
        })
    }
    pub(super) fn inbox_filter(&self, mode: SemanticMode) -> mail::PollFilter {
        let mut filter = self.filter();
        filter.rules_only = mode == SemanticMode::Disabled;
        filter.technical.clear();
        filter
    }

    pub(super) fn filter(&self) -> mail::PollFilter {
        let mut done_ids = HashSet::new();
        for r in &self.persisted.tasks {
            done_ids.extend(r.batches.iter().filter_map(|b| b.done_message_id.clone()));
            done_ids.extend(r.pending_done.as_ref().and_then(|p|p.message_id.clone()));
        }
        done_ids.extend(self.persisted.sent_done_tasks.values().filter_map(|v|v.message_id.clone()));
        mail::PollFilter {
            rules_only: false,
            baseline: self.persisted.mail_baseline.clone(),
            done_ids,
            processed: self.persisted.processed_email_ids.clone(),
            failed: self.reported_failed_email_ids.clone(),
            technical: self.suppressed_technical_email_ids.clone(),
            in_flight: self.in_flight_email_ids.clone(),
        }
    }
    pub(super) fn aliases(
        &mut self,
        aliases: Vec<(String, String)>,
        mut seen: Vec<String>,
        save: impl FnOnce(&PersistedState) -> Result<(), String>,
    ) -> Result<(), String> {
        let mut deferred_aliases = vec![];
        let mut cancelled = vec![];
        let mut notes = HashMap::new();
        for (mid, key) in aliases {
            if self.persisted.processed_email_ids.contains(&mid) || seen.contains(&mid) {
                if self.persisted.cancelled_email_ids.contains(&mid) {
                    cancelled.push(key.clone())
                }
                if let Some(chain) = self.persisted.settled_note_chains.get(&mid) {
                    notes.insert(key.clone(), chain.clone());
                }
                seen.push(key);
            } else if self.suppressed_technical_email_ids.contains(&mid) {
                if let Some(b) = self
                    .blocked_mails
                    .iter_mut()
                    .find(|b| b.mail.email_id == mid)
                {
                    if !b.mail.supplemented_ids.contains(&key) {
                        b.mail.supplemented_ids.push(key.clone());
                    }
                }
                if self.persisted.deferred_mail.get(&mid).is_some_and(|d|!d.aliases.contains(&key)) {
                    deferred_aliases.push((mid,key.clone()));
                }
                self.suppressed_technical_email_ids.insert(key);
            } else {
                let set = if self.in_flight_email_ids.contains(&mid) {
                    &mut self.in_flight_email_ids
                } else if self.reported_failed_email_ids.contains(&mid) {
                    &mut self.reported_failed_email_ids
                } else {
                    continue;
                };
                set.insert(key.clone());
                if let Some(p) = self
                    .pending_mail
                    .iter_mut()
                    .find(|p| p.draft.request.chain_seen_ids.contains(&mid))
                {
                    if !p.draft.request.chain_seen_ids.contains(&key) {
                        p.draft.request.chain_seen_ids.push(key);
                    }
                }
            }
        }
        if deferred_aliases.is_empty() {
            return self.record_seen_ids(seen,cancelled,notes,save);
        }
        let mut db = self.persisted.clone();
        for (mid,key) in deferred_aliases {
            db.deferred_mail.get_mut(&mid).unwrap().aliases.push(key);
        }
        db.processed_email_ids.extend(seen);
        db.cancelled_email_ids.extend(cancelled);
        db.settled_note_chains.extend(notes);
        save(&db)?;
        self.persisted = db;
        Ok(())
    }
    fn record_seen_ids(
        &mut self,
        seen: Vec<String>,
        cancel: Vec<String>,
        notes: HashMap<String, String>,
        save: impl FnOnce(&PersistedState) -> Result<(), String>,
    ) -> Result<(), String> {
        if seen.is_empty() {
            return Ok(());
        }
        let mut db = self.persisted.clone();
        let deferred = seen.iter().filter(|id| db.deferred_mail.contains_key(*id)).cloned().collect::<Vec<_>>();
        if !deferred.is_empty() && cancel.is_empty() {
            db.settle_chain(&deferred, "已核对");
        }
        db.processed_email_ids.extend(seen);
        db.settle_chain(&cancel, "已取消");
        db.cancelled_email_ids.extend(cancel);
        db.settled_note_chains.extend(notes);
        save(&db)?;
        self.persisted = db;
        Ok(())
    }
    fn active(&self, key: &str) -> Option<&Pending> {
        self.pending_mail.iter().find(|p| {
            p.draft.chain_key == key
                && !self.persisted.processed_email_ids.contains(key)
                && !self.persisted.cancelled_email_ids.contains(key)
        })
    }
    // Match an entire parent level before looking further back. A draft and
    // the DONE it replied to are distinct targets even with the same subject.
    fn link(&self, m: &mail::FailedDispatchEmail) -> Option<Link<'_>> {
        let db = &self.persisted;
        let same = |sender: &str| !m.sender.is_empty() && m.sender.eq_ignore_ascii_case(sender);
        let level = |ids_at_level: &[String]| {
            let mut target = None;
            let mut add = |v| {
                target = Some(if target.is_none_or(|old|old == v) { v } else { Link::Unclear });
            };
            for id in ids_at_level {
                let mut known = false;
                for p in &self.pending_mail {
                    let d = &p.draft;
                    if (d.request.chain_seen_ids.contains(id)
                        || db.settled_note_chains.get(id) == Some(&d.chain_key))
                        && self.active(&d.chain_key).is_some() {
                        known = true;
                        add(if same(&d.source.sender) {Link::Draft(&d.chain_key)} else {Link::Unclear});
                    }
                }
                let pending_id = db.settled_note_chains.get(id).unwrap_or(id);
                if let Some((mid, b)) = db.deferred_mail.get_key_value(pending_id).filter(|_| !known) {
                    known = true;
                    // A reference to an unexamined reply identifies that exact
                    // message. Its earlier parent is only a dependency, not an
                    // instruction to continue or cancel the entire thread.
                    add(if same(&b.sender) {Link::Draft(mid)} else {Link::Unclear});
                }
                let receipts: Vec<_> = db.sent_done_tasks.values()
                    .filter(|v| v.message_id.as_ref() == Some(id)).collect();
                for (i, r) in db.tasks.iter().enumerate() {
                    let pending = r.pending_done.as_ref().filter(|p|p.message_id.as_ref()==Some(id));
                    for (j,b) in r.batches.iter().enumerate() {
                        if b.local {continue;}
                        let hit = b.done_message_id.as_ref() == Some(id) || b.owns(None,id)
                            || pending.and_then(|p|p.dispatch_email_id.as_deref()).is_some_and(|v|b.owns(None,v))
                            || receipts.iter().any(|v| v.task_id.eq_ignore_ascii_case(&r.task_id)
                                && v.dispatch_email_id.as_deref().is_some_and(|v| b.owns(None,v)));
                        if !hit {continue;}
                        known = true;
                        let sender = b.mail_sender.as_deref().unwrap_or(self.config.gmail_account.trim());
                        add(if same(sender) {Link::Batch(i,j)} else {Link::Unclear});
                    }
                }
                if !known && (mail::system_done_id(id) || !receipts.is_empty()) {
                    add(Link::Unclear);
                }
            }
            target
        };
        level(&m.in_reply_to).or_else(||m.references.iter().rev()
            .find_map(|id|level(std::slice::from_ref(id))))
    }

    pub(super) fn linked_task(&self, mail: &mail::FailedDispatchEmail) -> Option<&str> {
        match self.link(mail) {
            Some(Link::Batch(i,_)) => Some(&self.persisted.tasks[i].task_id),
            _ => None,
        }
    }

    fn previous_key(&self, m: &mail::FailedDispatchEmail) -> Option<&str> {
        if !m.in_reply_to.is_empty() || !m.references.is_empty() {
            return match self.link(m) {
                Some(Link::Draft(key)) => Some(key),
                _ => None,
            };
        }
        let same_sender = |s: &str| !m.sender.is_empty() && m.sender.eq_ignore_ascii_case(s);
        let live = |p: &Pending| same_sender(&p.draft.source.sender)
            && self.active(&p.draft.chain_key).is_some();
        let subject = crate::parser::normalize_reply_subject(&m.subject);
        // A title match alone cannot bind a full mode request to a draft.
        // Single-field corrections still use the existing subject fallback.
        if subject == m.subject.trim() || subject.is_empty()
            || dispatch_fallback::has_mode_goal(&m.raw_body)
        {
            return None;
        }
        let mut candidates = self
            .pending_mail
            .iter()
            .filter(|p| {
                live(p)
                    && crate::parser::normalize_reply_subject(&p.draft.source.subject) == subject
            })
            .map(|p| p.draft.chain_key.as_str());
        // Only a reply without headers can fall back to an unparsed original.
        {
            let mut roots = self.blocked_mails.iter().filter(|b| {
                b.mail.email_id == b.bound_chain_key && b.mail.email_id != m.email_id
                    && self.persisted.deferred_mail.contains_key(&b.mail.email_id)
                    && self.active(&b.bound_chain_key).is_none()
                    && same_sender(&b.mail.sender)
                    && crate::parser::normalize_reply_subject(&b.mail.subject) == subject
            });
            if let Some(b) = roots.next() {
                return (roots.next().is_none() && candidates.next().is_none())
                    .then_some(b.bound_chain_key.as_str());
            }
        }
        let key = candidates.next()?;
        candidates.next().is_none().then_some(key)
    }
    #[cfg(test)]
    fn previous(&self, m: &mail::FailedDispatchEmail) -> Option<&Draft> {
        self.active(self.previous_key(m)?).map(|p| &p.draft)
    }
    fn block(&mut self, key: &str, mail: mail::FailedDispatchEmail) {
        if let Some(b) = self.blocked_mails.iter_mut().find(|b| b.mail.email_id == mail.email_id) {
            b.bound_chain_key = key.to_owned();
            return;
        }
        self.suppressed_technical_email_ids.extend(ids(&mail));
        self.blocked_mails.push(BlockedMail {
            bound_chain_key: key.into(),
            mail,
        });
    }
    #[cfg(test)]
    fn take_samples(&mut self, key: Option<&str>) -> Vec<BlockedMail> {
        let (replay, rest): (Vec<_>, _) = std::mem::take(&mut self.blocked_mails)
            .into_iter()
            .partition(|b| key.is_none_or(|k| k == b.bound_chain_key));
        self.blocked_mails = rest;
        for b in &replay {
            for id in ids(&b.mail) {
                self.suppressed_technical_email_ids.remove(&id);
            }
        }
        replay
    }
    #[cfg(test)]
    fn replay_prior(&mut self, b: &BlockedMail) -> Result<Option<Draft>, ()> {
        if self
            .blocked_mails
            .iter()
            .any(|head| head.bound_chain_key == b.bound_chain_key)
        {
            self.block(&b.bound_chain_key, b.mail.clone());
            return Err(());
        }
        // An earlier reply in this batch may have started its own chain.
        let Some(key) = self.previous_key(&b.mail) else {
            return Ok(None);
        };
        if self
            .blocked_mails
            .iter()
            .any(|head| head.bound_chain_key == key)
        {
            let key = key.to_owned();
            self.block(&key, b.mail.clone());
            return Err(());
        }
        Ok(self.active(key).map(|p| p.draft.clone()))
    }
    fn remove_chain(&mut self, chain: &[String]) {
        self.ephemeral_mail_notices
            .retain(|n| !chain.contains(&n.chain_key));
        self.blocked_mails.retain(|b| {
            if !chain.contains(&b.mail.email_id) {
                return true;
            }
            for id in ids(&b.mail) {
                self.suppressed_technical_email_ids.remove(&id);
            }
            false
        });
        self.pending_mail.retain(|p| {
            !p.draft
                .request
                .chain_seen_ids
                .iter()
                .any(|id| chain.contains(id))
        });
        for id in chain {
            self.reported_failed_email_ids.remove(id);
            self.in_flight_email_ids.remove(id);
        }
    }
    fn pending(&mut self, mut draft: Draft, submission_token: Option<String>) {
        let chain = &mut draft.request.chain_seen_ids;
        if let Some(p) = self.pending_mail.iter().find(|p| {
            p.draft
                .request
                .chain_seen_ids
                .iter()
                .any(|id| chain.contains(id))
        }) {
            for id in &p.draft.request.chain_seen_ids {
                if !chain.contains(id) {
                    chain.push(id.clone())
                }
            }
        }
        self.pending_mail
            .retain(|p| p.draft.chain_key != draft.chain_key);
        for id in chain.iter() {
            self.reported_failed_email_ids.remove(id);
            self.in_flight_email_ids.remove(id);
        }
        if submission_token.is_some() {
            self.in_flight_email_ids.extend(chain.iter().cloned())
        } else {
            self.reported_failed_email_ids.extend(chain.iter().cloned())
        }
        self.pending_mail.push(Pending {
            draft,
            submission_token,
        });
    }
    fn cancel(
        &mut self,
        prior: Option<&Draft>,
        reply: &[String],
        only: bool,
        save: impl FnOnce(&PersistedState) -> Result<(), String>,
    ) -> Result<(), String> {
        let live = prior
            .and_then(|old| {
                self.pending_mail.iter().find(|p| {
                    p.draft
                        .request
                        .chain_seen_ids
                        .contains(&old.source.email_id)
                })
            })
            .map(|p| p.draft.request.chain_seen_ids.clone())
            .or_else(|| prior.filter(|old| self.persisted.deferred_mail.contains_key(&old.chain_key))
                .map(|old| old.request.chain_seen_ids.clone()))
            .unwrap_or_default();
        let mut seen = live.clone();
        if only {
            seen.extend_from_slice(reply)
        }
        let cancelled = if live.is_empty() {
            vec![]
        } else {
            seen.clone()
        };
        self.record_seen_ids(seen, cancelled, HashMap::new(), save)?;
        self.remove_chain(&live);
        if live.is_empty()
            && prior.is_some_and(|d| {
                self.persisted
                    .processed_email_ids
                    .contains(&d.source.email_id)
                    && !self
                        .persisted
                        .cancelled_email_ids
                        .contains(&d.source.email_id)
            })
        {
            append_poller_log_lines(&["原邮件已提交，取消未改变已提交任务".into()])
        }
        Ok(())
    }
}

pub(super) fn route_steps(
    task: &mut DispatchTask,
    allowed: &[AgentKind],
    caps: &[AgentCapability],
) -> Result<(), String> {
    if !allowed.iter().any(|a| a.executable()) {
        return Err("本会话没有可用的执行成员，请新建会话".into());
    }
    task.allowed_agents = Some(allowed.to_vec());
    let resolver = turn::FieldDefaultsResolver(caps);
    if task.mode.paired() {
        let [a,b] = task.steps.as_slice() else {return Err("请指定执行与审查成员".into())};
        let choice = |s: &TaskStep| mobile::RoleChoice {
            agent: s.agent, selection: mobile::ChatSelection {
                model: s.explicit_model.clone(), effort: s.explicit_effort.clone(),
            },
        };
        let roles = mobile::CollabRoles {execute: choice(a), review: choice(b)};
        task.steps = collaboration::steps(&resolver, &roles, &task.description);
    }
    let desc = if task.steps.len() == 1 {
        &task.description[..]
    } else {
        ""
    };
    for step in &mut task.steps {
        if step.auto_routed {
            let d = router::route_dispatch_with_allowed(
                None,
                &step.instruction,
                desc,
                step.explicit_model.as_deref(),
                step.explicit_effort.as_deref(),
                Some(allowed),
            );
            step.agent = d.agent;
        }
        if !step.agent.executable() || !allowed.contains(&step.agent) {
            return Err(format!(
                "步骤 {} 的 {} 未准入本会话",
                step.index,
                step.agent.display_name()
            ));
        }
        if task.mode.paired() { continue; }
        let role = step.role;
        *step = resolver.step(
            step.index, step.agent, std::mem::take(&mut step.instruction), step.auto_routed,
            step.explicit_model.take(), step.explicit_effort.take(),
        );
        step.role = role;
    }
    crate::parser::validate_ultra_subagent_policy(task)
}
fn reserve(
    g: &mut SharedInner,
    req: &MailExecutionRequest,
    staging: &mut Staging,
    save: impl FnOnce(&PersistedState) -> Result<(), String>,
) -> Result<PausedTaskState, String> {
    let mut db = g.persisted.clone();
    let mut task = req.task.clone();
    // A fresh numbered dispatch retains its session and prior batches. Reuse the
    // ordinary reservation so the new checkpoint and its mail chain commit once.
    let previous = db.tasks.iter().position(|r| r.task_id.eq_ignore_ascii_case(&task.task_id))
        .map(|i| db.tasks.remove(i));
    let (mut sid, mut title, allowed, existing, note) = if let Some(r) = &previous {
        task.task_id.clone_from(&r.task_id);
        if r.batches.last().and_then(|b| b.mail_sender.as_deref())
            .is_some_and(|sender|!sender.eq_ignore_ascii_case(&req.sender)) {
            return Err("发件人与原委托不符，待核对".into());
        }
        if !matches!(r.status, TaskStatus::Completed | TaskStatus::Interrupted)
            || r.pending_done.is_some() || !req.independent_steps || task.steps.is_empty()
            || task.email_id.trim().is_empty() || r.batches.iter().any(|b| b.owns(None, &task.email_id))
        {
            return Err("已有同号任务，请补充任务编号".into());
        }
        let s = db.sessions.iter().find(|s| Some(&s.id) == r.session_id.as_ref()).ok_or("原会话已删除")?;
        (s.id.clone(), s.title.clone(), normalize_allowed_agents(Some(s.allowed_agents.clone())), true, None)
    } else {
        resolve_or_create_session_in_list_with_projects(&mut db.sessions, &mut db.projects, &task)
    };
    if !existing {
        let s = db.sessions.iter_mut().find(|s| s.id == sid).unwrap();
        if let Some(old) = staging
            .allocation(&task)
            .filter(|id| !g.persisted.sessions.iter().any(|s| s.id == *id))
        {
            sid = old;
            s.id = sid.clone()
        }
        if let Some(display) = req.title.as_ref().filter(|_| task.session_name.is_none()) {
            title.clone_from(display);
            s.title.clone_from(display);
            s.mobile_title = Some(clean_mobile(&g.config, display));
        } else if req.unnumbered && task.session_name.is_none() {
            let content = if task.description.trim().is_empty() {
                task.steps.first().map_or("", |step| step.instruction.as_str())
            } else {
                &task.description
            };
            let (desktop, mobile) = derive_new_session_titles(&g.config, None, content, &[]);
            title.clone_from(&desktop);
            s.title = desktop;
            s.mobile_title = Some(mobile);
        } else {
            s.mobile_title = Some(dispatch_mobile_title(&g.config, &task, &s.title));
        }
    }
    route_steps(&mut task, &allowed, &g.capabilities)?;
    for step in task.steps.iter().filter(|s|s.role.is_some()) {
        if let Some(model) = &step.explicit_model {
            if clean_mobile(&g.config, model) != *model
                || step.agent == AgentKind::Gemini && !capabilities::safe_agy_option(&g.config,model) {
                return Err(format!("第 {} 步模型不可用", step.index));
            }
        }
    }
    if task.steps.is_empty() {
        return Err("请补充步骤".into());
    }
    resolve_session_workdir_in_state(&db, &sid)?;
    staging.attach(&db, &sid, &mut task)?;
    let now = now_str();
    let (logs, text) = build_dispatch_initial_logs_and_muse_text(
        &now,
        &format!("会话「{title}」"),
        note.as_deref(),
        &task,
        req.fallback_audit.as_ref(),
    );
    let mut rec = TaskRecord {
        loop_state: None,
        legacy_generation: None,
        batches: vec![],
        delivered_attachments: task.dispatch_attachments.clone(),
        task_id: task.task_id.clone(),
        description: task.description.clone(),
        mode: task.mode,
        status: TaskStatus::Pending,
        current_step: "等待执行".into(),
        logs,
        created_at: now.clone(),
        updated_at: now,
        pending_done: None,
        session_id: Some(sid),
        paused_state: None,
    };
    if let Some(mut old) = previous {
        rec.batches = old.batches;
        rec.created_at = old.created_at;
        old.logs.append(&mut rec.logs);
        rec.logs = old.logs;
        old.delivered_attachments.append(&mut rec.delivered_attachments);
        rec.delivered_attachments = old.delivered_attachments;
    }
    db.settle_chain(&req.chain_seen_ids, "已受理");
    let p = mail_recovery::reserve(&mut db, &req.chain_seen_ids, rec, task, text, note, Some(req), save)?;
    g.persisted = db;
    Ok(p)
}
pub(super) fn extend_resume(
    p: &mut PausedTaskState,
    req: &mut MailExecutionRequest,
    allowed: &[AgentKind],
    caps: &[AgentCapability],
    local: bool,
) -> Result<(), String> {
    let t = &mut req.task;
    let pos = p.failed_step_pos;
    let step = p.task.steps.get(pos).ok_or("恢复位置已变化")?;
    if t.return_files.is_none() && !t.clear_return_files {
        t.return_files = p.task.return_files.clone();
        t.clear_return_files = p.task.clear_return_files
    }
    let extra = format!("{}\n{}", t.description, t.requirements);
    if req.action == Action::Takeover {
        let r = req.takeover_request.as_ref().ok_or("缺少接手信息")?;
        let requested_model = r.model.clone();
        let requested_effort = r.effort.clone();
        t.takeover = Some(EmailTakeover {
            step_index: r.step_index.unwrap_or(step.index),
            agent: r.agent,
            model: r.model.clone(),
            effort: r.effort.clone(),
        });
        resolve_email_takeover(t, p, allowed, caps)?;
        let r = t.takeover.as_ref().unwrap();
        let takeover_agent = r.agent.unwrap();
        let (_, resumed) = prepare_takeover(
            p,
            takeover_agent,
            r.model.clone(),
            r.effort.clone(),
            (requested_model, requested_effort),
            Some(&extra),
            Some(t),
            local,
        );
        p.task = resumed;
    } else {
        p.task.return_files = t.return_files.clone();
        p.task.clear_return_files = t.clear_return_files;
        if req.independent_steps && !t.steps.is_empty() {
            let last = p.task.steps.iter().map(|s| s.index).max().unwrap_or(0);
            for (offset, step) in t.steps.iter_mut().enumerate() {
                step.index = last.checked_add(offset + 1).ok_or("步骤编号溢出")?
            }
            p.task.steps.extend(t.steps.clone());
            if !extra.trim().is_empty() {
                p.task.requirements.push_str(&format!("\n{}", extra.trim()))
            }
        } else {
            let instruction = t.steps.first().map_or("", |s| s.instruction.as_str());
            p.task.steps[pos].instruction.push_str(&format!(
                "\n\n后续邮件：{}\n{}",
                extra.trim(),
                instruction
            ));
        }
        if !t.expected_return.is_empty() {
            p.task.expected_return = t.expected_return.clone()
        }
        if !t.checkpoints.is_empty() {
            p.task.checkpoints = t.checkpoints.clone()
        }
    }
    if p.task
        .steps
        .iter()
        .skip(pos)
        .any(|s| !allowed.contains(&s.agent))
    {
        return Err("后续步骤未准入本会话".into());
    }
    for step in p.task.steps.iter().skip(pos) {
        crate::parser::validate_ultra_step_subagent_policy(
            step.index,
            step.effective_effort.as_deref(),
            step.effort,
            &[&step.instruction, &p.task.requirements],
        )?;
    }
    let mut duplicates = 0;
    for a in &t.dispatch_attachments {
        if p.task.dispatch_attachments.iter().any(|old| old.saved_path == a.saved_path) {
            duplicates += 1;
        } else {
            p.task.dispatch_attachments.push(a.clone());
        }
    }
    p.task
        .dispatch_attachment_notes
        .extend(t.dispatch_attachment_notes.clone());
    p.task.dispatch_attachment_total_count += t.dispatch_attachment_total_count.saturating_sub(duplicates);
    p.task.dispatch_attachment_total_count = p.task.dispatch_attachment_total_count.max(p.task.dispatch_attachments.len());
    p.review_step_indices = identify_review_step_indices(&p.task);
    Ok(())
}
struct Job {
    p: PausedTaskState,
    allowed: Vec<AgentKind>,
    trigger: String,
}
fn commit(
    g: &mut SharedInner,
    sid: &str,
    mut req: MailExecutionRequest,
    revision: Option<&str>,
    staging: &mut Staging,
    save: impl FnOnce(&PersistedState) -> Result<(), String>,
) -> Result<Job, SubmitError> {
    let mut db = g.persisted.clone();
    let idx = db
        .tasks
        .iter()
        .position(|r| r.task_id == req.task.task_id && r.session_id.as_deref() == Some(sid))
        .ok_or("未找到目标任务")?;
    let r = &db.tasks[idx];
    let session = db
        .sessions
        .iter()
        .find(|s| s.id == sid)
        .ok_or("会话已删除")?;
    let root = resolve_session_workdir_in_state(&db, sid)?;
    if !mobile::mail_slot_current(r, session, revision) {
        return Err("排队期间任务已变化，请核实当前步骤后再发。".into());
    }
    if r.pending_done.is_some() && matches!(r.status, TaskStatus::Completed | TaskStatus::Interrupted) {
        return Err("原任务仍在发信".into());
    }
    let suspended = g
        .suspended_email_tasks
        .get(sid)
        .and_then(|v| v.iter().position(|id| id == &r.task_id));
    let allowed = normalize_allowed_agents(Some(session.allowed_agents.clone()));
    let trigger = next_message_id();
    route_steps(&mut req.task, &allowed, &g.capabilities)?;
    let mut p = match r.status {
        TaskStatus::Paused => r.paused_state.clone().ok_or("没有可恢复的暂停步骤")?,
        _ if req.action == Action::Takeover => return Err(takeover_unavailable(&r.status).into()),
        _ if suspended.is_some() => {
            r.paused_state.clone().ok_or("挂起步骤已变化，请刷新后确认")?
        }
        TaskStatus::Completed | TaskStatus::Interrupted if !req.task.steps.is_empty() => {
            mobile::checkpoint(req.task.clone(), session, &trigger, None)
        }
        TaskStatus::Completed | TaskStatus::Interrupted => {
            return Err("没有可恢复的步骤，请补充新步骤".into())
        }
        _ => return Err("目标任务仍在执行或发信".into()),
    };
    let resume = r.status == TaskStatus::Paused || suspended.is_some();
    staging
        .attach(&db, sid, &mut req.task)
        .map_err(SubmitError::Storage)?;
    let r = &mut db.tasks[idx];
    if resume {
        if r.status == TaskStatus::Paused {
            quota::stop(r, quota::Stop::Takeover);
            begin_paused_takeover(r, sid)?;
        }
        p.quota_wait = None;
        let local = mobile::origin(r, Some(&p.task)) == mobile::Origin::LocalOnly;
        extend_resume(&mut p, &mut req, &allowed, &g.capabilities, local)?;
    } else {
        p.task = req.task.clone()
    }
    if !r.batches.last().is_some_and(|b| b.matches(sid, &p.task)) {
        r.batches.push(Batch::new(
            sid,
            &p.muse_msg_id,
            &p.task.email_id,
            &p.task.steps,
            false,
        ));
    }
    let batch = r.batches.last_mut().unwrap();
    batch.sync_mail(&p.task);
    if !resume {
        batch.control.root = Some(root);
        batch.mail_sender = Some(req.sender.clone()).filter(|v| !v.is_empty());
        batch.mail_title = req.title.clone();
        r.mode = p.task.mode;
        r.loop_state = None;
    } else if r.loop_state.is_some() {
        loop_mode::resume(r, &mut p);
    }
    execution::start(r, &p);
    let now = now_str();
    let (logs, text) = build_dispatch_initial_logs_and_muse_text(
        &now,
        &session.title,
        None,
        &req.task,
        req.fallback_audit.as_ref(),
    );
    r.logs.extend(logs);
    r.logs.push(format!("触发邮件 {}", req.task.email_id));
    r.updated_at = now.clone();
    for a in &p.task.dispatch_attachments {
        if !r.delivered_attachments.contains(a) {
            r.delivered_attachments.push(a.clone())
        }
    }
    let s = db.sessions.iter_mut().find(|s| s.id == sid).unwrap();
    if req.action == Action::Takeover {
        if let Some(previous) = &g.persisted.tasks[idx].paused_state {
            execution::reset_changed_model(s, previous, &p.task);
        }
    }
    for m in &mut s.messages {
        if m.id == p.muse_msg_id {
            m.is_queued = false
        }
    }
    s.updated_at = now.clone();
    s.messages.push(ChatMessage {
        id: trigger.clone(),
        sender: ChatSender::Muse,
        content: text,
        timestamp: now,
        task_id: Some(r.task_id.clone()),
        attachments: vec![],
        is_status: false,
        process_events: vec![],
        process_duration_secs: None,
        is_queued: false,
        turn_meta: None,
    });
    db.settle_chain(&req.chain_seen_ids, "已受理");
    db.processed_email_ids.extend(req.chain_seen_ids);
    save(&db).map_err(SubmitError::Storage)?;
    g.persisted = db;
    if let Some(i) = suspended {
        let tasks = g.suspended_email_tasks.get_mut(sid).unwrap();
        tasks.remove(i);
        if tasks.is_empty() {
            g.suspended_email_tasks.remove(sid);
        }
    }
    Ok(Job {
        p,
        allowed,
        trigger,
    })
}

pub(super) fn cleanup(g: &SharedInner, failed: &[String]) {
    cleanup_at(g, &config::resolve_data_dir(), failed)
}
fn cleanup_at(g: &SharedInner, root: &Path, failed: &[String]) {
    if let Err(e) = Staging::open(root).and_then(|mut s| s.settle(&g.persisted, failed)) {
        append_poller_log_lines(&[format!("附件索引待恢复：{e}")])
    }
}
impl PersistedState {
    pub(super) fn store_notice(&mut self, n: &MailNotice) {
        if self
            .mail_notices
            .iter()
            .any(|v| v.chain_key == n.chain_key && v.token == n.token)
        {
            return;
        }
        let now = chrono::DateTime::from_timestamp_millis(n.updated_at_ms)
            .unwrap()
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
        let title = format!("{} · 待补邮件", n.task_label);
        let session = if let Some(i) = self.sessions.iter().position(|s| s.id == n.session_id) {
            &mut self.sessions[i]
        } else {
            self.sessions.push(Session {
                id: n.session_id.clone(),
                title: title.clone(),
                mobile_title: Some(title),
                created_at: now.clone(),
                updated_at: now.clone(),
                allowed_agents: AgentKind::all(),
                messages: vec![],
                native_sessions: HashMap::new(),
                last_execution: None,
                running_count: 0,
                queued_count: 0,
                project_id: None,
            });
            self.sessions.last_mut().unwrap()
        };
        session.updated_at = now.clone();
        if !session.messages.iter().any(|m| m.id == n.message_id) {
            session.messages.push(ChatMessage {
                id: n.message_id.clone(),
                sender: ChatSender::Muse,
                content: n.summary.clone(),
                timestamp: now,
                task_id: None,
                attachments: vec![],
                is_status: false,
                process_events: vec![],
                process_duration_secs: None,
                is_queued: false,
                turn_meta: None,
            });
        }
        self.mail_notices.retain(|v| v.chain_key != n.chain_key);
        self.mail_notices.push(n.clone());
    }
}
impl SharedInner {
    pub(crate) fn notice_view(&self) -> std::borrow::Cow<'_, PersistedState> {
        let mut view = self.mail_notice_view();
        // Storage failures are display-only. A later unrelated save must never persist a failed transition.
        for (tid, (sid, message)) in &self.execution_notices {
            let db = view.to_mut();
            if let Some(s) = db.sessions.iter_mut().find(|s| &s.id == sid) {
                s.messages.push(message.clone());
            }
            if let Some(r) = db.tasks.iter_mut().find(|r| &r.task_id == tid && r.status == TaskStatus::Running) {
                r.status = TaskStatus::Interrupted;
                r.current_step.clone_from(&message.content);
            }
        }
        view
    }

    pub(super) fn mail_notice_view(&self) -> std::borrow::Cow<'_, PersistedState> {
        if self.ephemeral_mail_notices.is_empty() {
            return std::borrow::Cow::Borrowed(&self.persisted);
        }
        let mut db = self.persisted.clone();
        for n in &self.ephemeral_mail_notices {
            db.store_notice(n);
        }
        std::borrow::Cow::Owned(db)
    }
}
fn takeover_unavailable(status: &TaskStatus) -> String {
    let action = match status {
        TaskStatus::Running | TaskStatus::Pending =>
            "请在任务详情选择暂停，等状态变为已暂停后，用原任务编号重发接手 DISPATCH，并注明接手步骤。",
        _ => "请核对任务详情。已结束的任务如需继续，请使用新编号派发新任务；接手其他暂停任务请填写对应编号和步骤。",
    };
    format!("目标未暂停（{}），本次接手未入队。{action}", status.as_zh())
}

// A takeover of a running or finished task cannot be fixed by supplying a step.
// Settle the mail and its notice together, including when status changed in queue.
fn reject_unpaused(
    g: &mut SharedInner,
    d: &Draft,
    save: impl FnOnce(&PersistedState) -> Result<(), String>,
) -> Result<Option<String>, String> {
    if d.request.action != Action::Takeover { return Ok(None); }
    let Some(r) = g.persisted.tasks.iter().find(|r| r.task_id == d.request.task.task_id)
        .filter(|r| r.status != TaskStatus::Paused) else { return Ok(None) };
    let reason = takeover_unavailable(&r.status);
    let chain = &d.request.chain_seen_ids;
    let mut db = g.persisted.clone();
    db.settle_chain(chain, &reason);
    db.processed_email_ids.extend(chain.iter().cloned());
    if let Some(session) = db.sessions.iter_mut().find(|s| Some(&s.id) == r.session_id.as_ref()) {
        session.updated_at = now_str();
        session.messages.push(ChatMessage {
            id: next_message_id(), sender: ChatSender::Muse,
            content: format!("{} · {reason}", r.task_id),
            timestamp: session.updated_at.clone(), task_id: Some(r.task_id.clone()),
            attachments: vec![], is_status: true, process_events: vec![],
            process_duration_secs: None, is_queued: false,
            turn_meta: None,
        });
    }
    save(&db)?;
    g.persisted = db;
    g.remove_chain(chain);
    Ok(Some(reason))
}

fn defer(
    g: &mut SharedInner,
    mut d: Draft,
    slot: Slot,
    error: String,
    save: Option<impl FnOnce(&PersistedState) -> Result<(), String>>,
) {
    let kind = if d.pending_slot.is_some() {
        MailNoticeKind::Clarify
    } else {
        MailNoticeKind::Rejected
    };
    d.pending_slot = Some(slot.clone());
    d.pending_issues.retain(|(s, _)| s != &slot);
    d.pending_issues.insert(0, (slot.clone(), error.clone()));
    d.source.error = error.clone();
    let label = if d.request.task.task_id.is_empty() {
        d.source.subject.clone()
    } else {
        d.request.task.task_id.clone()
    };
    let action = match slot {
        Slot::Retry => "请排除上述问题后重新发送 DISPATCH。",
        _ => "请回复原邮件补齐上述信息，或回复“撤回待补稿”。",
    };
    let summary = format!("待补邮件 · 本次请求尚未执行 · {}\n{error}\n{action}", d.source.subject);
    // Rebuilding the original mail can change v2.2.27's reply hint to Retry.
    // Keep the existing notice and its alert token when the error is unchanged.
    let previous = if slot == Slot::Retry && d.chain_key == d.source.email_id && kind == MailNoticeKind::Clarify {
        g.persisted.mail_notices.iter().find(|n| {
            n.chain_key == d.chain_key && n.kind == kind && n.summary.lines().nth(1) == Some(error.as_str())
        })
    } else {
        None
    };
    let n = previous.cloned().unwrap_or_else(|| {
        mail_notice(g, &d.chain_key, &d.source.email_id, label, kind, summary)
    });
    g.pending(d.clone(), None);
    g.ephemeral_mail_notices.retain(|old| old.chain_key != n.chain_key);
    if let Some(save) = save {
        let mut db = g.persisted.clone();
        for id in &d.request.chain_seen_ids {
            db.deferred_mail.remove(id);
        }
        db.mail_notices.retain(|v| v.chain_key == n.chain_key || !d.request.chain_seen_ids.contains(&v.chain_key));
        db.store_notice(&n);
        if save(&db).is_ok() {
            g.persisted = db;
            return;
        }
    }
    g.poller_status = format!("写盘失败，{}", n.summary);
    g.ephemeral_mail_notices.push(n);
}

fn mail_notice(g: &SharedInner, key: &str, id: &str, label: String, kind: MailNoticeKind, summary: String) -> MailNotice {
    let title = format!("{label} · 待补邮件");
    let hash = |v: &str| format!("{:x}", Sha256::digest(v.as_bytes()));
    let token = hash(&format!("{}\0{}", id, summary))[..16].to_owned();
    let view = g.notice_view();
    let sid = view
        .sessions
        .iter()
        .find(|s| s.title == title)
        .map(|s| s.id.clone())
        .unwrap_or_else(next_session_id);
    drop(view);
    MailNotice {
        id: hash(key),
        chain_key: key.to_owned(),
        session_id: sid,
        message_id: next_message_id(),
        task_label: label,
        kind,
        summary,
        token,
        updated_at_ms: chrono::Utc::now().timestamp_millis(),
    }
}

#[derive(Debug, serde::Serialize)]
enum SubmitError {
    Business(String),
    Storage(String),
}
impl From<String> for SubmitError {
    fn from(e: String) -> Self {
        Self::Business(e)
    }
}
impl From<&str> for SubmitError {
    fn from(e: &str) -> Self {
        Self::Business(e.into())
    }
}
fn submit(
    g: &mut SharedInner,
    sid: &str,
    token: &str,
    revision: Option<&str>,
    root: &Path,
    save: impl Copy + Fn(&PersistedState) -> Result<(), String>,
) -> Result<Option<Job>, SubmitError> {
    let Some(d) = g
        .pending_mail
        .iter()
        .find(|p| p.submission_token.as_deref() == Some(token))
        .map(|p| p.draft.clone())
    else {
        return Ok(None);
    };
    let chain = d.request.chain_seen_ids.clone();
    if chain
        .iter()
        .any(|id| g.persisted.processed_email_ids.contains(id))
    {
        g.remove_chain(&chain);
        return Ok(None);
    }
    let slot = match d.request.action {
        Action::Takeover => Slot::TakeoverStep,
        _ if d.request.task.steps.is_empty() => Slot::Steps,
        _ => Slot::Retry,
    };
    let result = match reject_unpaused(g, &d, save) {
        Ok(Some(reason)) => return Err(SubmitError::Business(reason)),
        Err(e) => Err(SubmitError::Storage(e)),
        Ok(None) => Staging::open(root)
            .map_err(SubmitError::Storage)
            .and_then(|mut staging| commit(g, sid, d.request.clone(), revision, &mut staging, save)),
    };
    match result {
        Ok(job) => {
            g.remove_chain(&chain);
            Ok(Some(job))
        }
        Err(e) => {
            match &e {
                SubmitError::Business(reason) => defer(g, d, slot, reason.clone(), Some(save)),
                SubmitError::Storage(reason) => defer(
                    g,
                    d,
                    Slot::Retry,
                    format!("写盘失败：{reason}"),
                    None::<fn(&PersistedState) -> Result<(), String>>,
                ),
            }
            Err(e)
        }
    }
}
fn related_states(
    g: &SharedInner,
    source: &mail::FailedDispatchEmail,
    old: Option<&Draft>,
) -> Vec<dispatch_fallback::MailState> {
    let mut states = mail_states(g, source);
    if g.linked_task(source).is_some() { return states; }
    if let Some(d) = old {
        for s in mail_states(g, &d.source) {
            if !states.iter().any(|a| a.id == s.id) {
                states.push(s)
            }
        }
    }
    states
}
enum Acceptance {
    Settled,
    Reserved(PausedTaskState),
    Queued {
        sid: String,
        token: String,
        revision: Option<String>,
        immediate: bool,
        queue: bool,
    },
}
// Only after this transition may the controller schedule work outside the lock.
fn accept(
    g: &mut SharedInner,
    m: mail::FailedDispatchEmail,
    prior: Option<&Draft>,
    result: Interpretation,
    root: &Path,
    save: impl Copy + Fn(&PersistedState) -> Result<(), String>,
) -> Result<Acceptance, String> {
    let reply = ids(&m);
    if g.persisted.processed_email_ids.contains(&m.email_id) {
        return Ok(Acceptance::Settled);
    }
    let linked = prior.map_or(&m, |d| &d.source);
    let target = g.link(linked);
    let reply_subject = crate::parser::normalize_reply_subject(&linked.subject) != linked.subject.trim();
    let done = mail::done_subject(&linked.subject);
    let has_refs = !linked.in_reply_to.is_empty() || !linked.references.is_empty();
    let mut result = result;
    let mut reason = None;
    if m.uncertain_origin {
        reason = Some("无法确认回信来源，待核对");
    } else if target == Some(Link::Unclear) {
        reason = Some("引用冲突、发件人不符或历史批次无法确认，待核对");
    } else if let Outcome::Work(d) = &mut result.outcome {
        let req = &mut d.request;
        let task = &mut req.task;
        let independent = req.independent_steps && !task.steps.is_empty() && req.action != Action::Takeover;
        // A reply with no reference cannot start another job over a matching draft.
        if prior.is_none() && !has_refs && reply_subject && task.steps.first().is_some_and(|s| s.role.is_some())
            && m.subject.trim().split_once([':', '：']).is_some_and(|(prefix, _)|
                ["Re", "回复", "答复"].iter().any(|p| prefix.eq_ignore_ascii_case(p)))
            && g.pending_mail.iter().any(|p| p.draft.pending_slot.is_some()
                && p.draft.source.sender.eq_ignore_ascii_case(&m.sender)
                && (p.draft.request.task.task_id.eq_ignore_ascii_case(&task.task_id)
                    || crate::parser::normalize_reply_subject(&p.draft.source.subject)
                        == crate::parser::normalize_reply_subject(&m.subject)))
        {
            g.hold(&m, &m.email_id, DeferredOffline, "请直接回复待补原信或另发新单", save)?;
            return Ok(Acceptance::Settled);
        }
        // An explicit new unnumbered dispatch can carry thread headers. Keep
        // its allocated ID instead of turning it into another batch of the parent.
        let fresh = req.unnumbered && req.action == Action::Dispatch && independent
            && task.task_id == d.source.task_id && prior.is_none();
        if let Some(Link::Batch(i,j)) = target.filter(|_| !fresh) {
            let r = &g.persisted.tasks[i];
            let terminal = matches!(r.status,TaskStatus::Completed | TaskStatus::Interrupted)
                && r.pending_done.is_none();
            // A reply completing a held request keeps its original UID and
            // dispatch identity even though d.source now contains the answer.
            let generated = task.task_id == mail::generated_id(&d.source.uid_key)
                || (task.email_id == linked.email_id
                    && task.task_id == mail::generated_id(&linked.uid_key));
            if !task.task_id.eq_ignore_ascii_case(&r.task_id) && !generated && !task.task_id.is_empty() {
                reason = Some("任务编号与引用批次冲突，待核对");
            } else if j+1 != r.batches.len() && !(terminal && independent) {
                reason = Some("回复指向历史批次，请核对当前任务和步骤");
            } else {
                task.task_id.clone_from(&r.task_id);
                if independent && terminal { req.action = Action::Dispatch; }
            }
        } else if !fresh && d.pending_slot.is_none() && target.is_none() && (reply_subject || has_refs || req.action != Action::Dispatch) {
            let mut candidates = mail_states(g,linked);
            // Mode headers already selected the explicit ID or a fresh UID.
            // Goal text must not add targets to this dispatch.
            if task.steps.first().is_some_and(|s| s.role.is_some())
                || prior.is_some_and(|d| d.pending_slot == Some(Slot::TaskId)) {
                candidates.retain(|v|v.id.eq_ignore_ascii_case(&task.task_id));
            }
            if candidates.len() > 1 || (has_refs && (!candidates.is_empty() || done))
                || (reply_subject && done && crate::parser::is_harness_subject(&linked.subject)
                    && candidates.is_empty() && prior.is_none()) {
                reason = Some("无法唯一确定回复对应的任务，请核对编号和引用");
            } else if let [only] = &candidates[..] {
                let r = g.persisted.tasks.iter().find(|r| r.task_id == only.id).unwrap();
                if task.task_id.eq_ignore_ascii_case(&r.task_id) {
                    task.task_id.clone_from(&r.task_id);
                }
                let redispatch = independent && r.pending_done.is_none()
                    && matches!(r.status, TaskStatus::Completed | TaskStatus::Interrupted)
                    && task.task_id == r.task_id;
                if r.batches.len() > 1 && !redispatch {
                    reason = Some("同号有多个批次，请回复对应批次的邮件");
                } else if r.batches.last().and_then(|b|b.mail_sender.as_ref())
                    .is_some_and(|v| !v.eq_ignore_ascii_case(&m.sender)) {
                    reason = Some("发件人与原委托不符，待核对");
                } else if reply_subject && redispatch {
                    // Plain semantic follow-ups still commit under the session slot.
                    req.action = Action::Dispatch;
                }
            }
        }
    } else if matches!(result.outcome,Outcome::TechnicalUnavailable(_))
        && (matches!(target,Some(Link::Batch(..))) || reply_subject && done)
        && m.raw_body.trim().is_empty() {
        reason = Some("回复未提供可执行的模式、步骤或接手信息，待核对");
    }
    if let Some(reason) = reason {
        let mut d = match result.outcome {
            Outcome::Work(d) => d,
            _ => Draft::unresolved(m),
        };
        d.pending_slot = Some(Slot::Retry);
        defer(g,d,Slot::Retry,reason.into(),Some(save));
        return Err(reason.into());
    }
    if result.cancel {
        g.cancel(
            prior,
            &reply,
            matches!(result.outcome, Outcome::Notify(_)),
            save,
        )?;
        cleanup_at(g, root, &[]);
    }
    let d = match result.outcome {
        Outcome::TechnicalUnavailable(error) => {
            let key = prior.map_or(&m.email_id, |old| &old.chain_key);
            let disposition = if error.starts_with("Disabled：") { DeferredOffline }
                else if semantic_router::paused_error(&error) { DeferredQuota }
                else { DeferredTechnical };
            g.hold(&m, key, disposition, &error, save)?;
            return Err(format!("{} 技术原因未理解，未执行：{error}", m.email_id));
        }
        Outcome::Notify(_) => {
            if !result.cancel {
                let mut notes = HashMap::new();
                if let Some(old) = prior.filter(|d| g.active(&d.chain_key).is_some()
                    || g.persisted.deferred_mail.contains_key(&d.chain_key)) {
                    notes.extend(reply.iter().map(|id| (id.clone(), old.chain_key.clone())));
                }
                g.record_seen_ids(reply, vec![], notes, save)?
            }
            return Ok(Acceptance::Settled);
        }
        Outcome::Work(d) => d,
    };
    if d.request
        .chain_seen_ids
        .iter()
        .any(|id| g.persisted.processed_email_ids.contains(id))
    {
        g.record_seen_ids(reply, vec![], HashMap::new(), save)?;
        return Err("原请求已办结，本次补答未重复提交".into());
    }
    let dispatch = &d.request.task.email_id;
    // Old records may have no batch (or a pruned seen list). Only an exact
    // original message ID proves a replay. A task number alone never does.
    if g.known_dispatch(dispatch) {
        g.record_seen_ids(d.request.chain_seen_ids, vec![], HashMap::new(), save)?;
        return Ok(Acceptance::Settled);
    }
    if let Some(reason) = reject_unpaused(g, &d, save)? {
        return Err(reason);
    }
    if let Some(slot) = d.pending_slot.clone() {
        let e = d.source.error.clone();
        defer(g, d, slot, e.clone(), Some(save));
        return Err(e);
    }
    if d.request.action == Action::Dispatch {
        let duplicate = g
            .persisted
            .tasks
            .iter()
            .any(|r| r.task_id == d.request.task.task_id);
        let result =
            Staging::open(root).and_then(|mut staging| reserve(g, &d.request, &mut staging, save));
        match result {
            Ok(p) => {
                g.remove_chain(&d.request.chain_seen_ids);
                cleanup_at(g, root, &[]);
                return Ok(Acceptance::Reserved(p));
            }
            Err(e) => {
                cleanup_at(g, root, &d.request.chain_seen_ids);
                defer(
                    g,
                    d,
                    if duplicate { Slot::TaskId } else { Slot::Retry },
                    e.clone(),
                    Some(save),
                );
                return Err(e);
            }
        }
    }
    let target = g
        .persisted
        .tasks
        .iter()
        .find(|r| r.task_id == d.request.task.task_id)
        .and_then(|r| {
            g.persisted
                .sessions
                .iter()
                .find(|s| Some(&s.id) == r.session_id.as_ref())
                .map(|s| (r, s))
        });
    let Some((r, s)) = target else {
        defer(
            g,
            d,
            Slot::TaskId,
            "未找到目标任务，请补充任务编号".into(),
            Some(save),
        );
        return Err("未找到目标任务".into());
    };
    let revision = (r.status == TaskStatus::Paused).then(|| mobile::revision(r, s));
    let sid = s.id.clone();
    let token = next_message_id();
    let immediate =
        d.request.task.send_mode == MessageSendMode::Immediate && r.status != TaskStatus::Running;
    let queue = d.request.task.send_mode == MessageSendMode::Queue;
    g.pending(d, Some(token.clone()));
    Ok(Acceptance::Queued {
        sid,
        token,
        revision,
        immediate,
        queue,
    })
}
// A ready draft remains provisional until replies fetched in the same poll
// have been reconciled. It has no execution token and no processed receipt.
struct ReadyMail {
    source: Source,
    prior: Option<Draft>,
    draft: Draft,
    other_manual: HashSet<String>,
}

impl SharedInner {
    fn prepare_incoming(&mut self, route: &Route, mode: SemanticMode, complete: bool, has_reply: bool, paused: Option<&str>,
        save: impl Copy + Fn(&PersistedState)->Result<(),String>) -> Result<Option<Option<Draft>>,String> {
        let Some(m) = route.source() else { return Ok(None); };
        if !self.poll_ready(m, mode, complete, paused.is_some()) { return Ok(None); }
        let prior = self.poll_prior(m);
        let target = self.previous_key(m).map(str::to_owned);
        let states = related_states(self, m, prior.as_ref());
        let local = MailDispatchCoordinator::local(route.clone(),prior.as_ref(), &states, mode);
        let needs_model = matches!(local.outcome, Outcome::TechnicalUnavailable(_));
        let key = target.as_deref().unwrap_or(&m.email_id);
        let legacy = self.persisted.mail_baseline.as_ref().is_some_and(|base| {
            m.uid_key.rsplit(':').next().and_then(|s|s.parse::<u32>().ok()).is_some_and(|uid|uid<=base.initial_max_uid)
        }) && !self.persisted.deferred_mail.contains_key(&m.email_id);
        if legacy && (needs_model || m.uncertain_origin) {
            self.hold(m,key,LegacyUnverified,"首次扫描无法确认来信意图", save)?;
            return Ok(None);
        }
        if needs_model && (mode == SemanticMode::Disabled || paused.is_some()) {
            let state = if mode == SemanticMode::Disabled { DeferredOffline } else { DeferredQuota };
            self.hold(m,key,state,paused.unwrap_or("语义关闭期间未执行"),save)?;
            return Ok(None);
        }
        let deferred = &self.persisted.deferred_mail;
        let old = deferred.get(&m.email_id);
        if needs_model || old.is_some() {
            // Follow manual replies up to their ancestors, including missing originals.
            // A self-bound offline parent alone must not block its retrying answer.
            let mut blocked = HashSet::new();
            for (id, reply) in deferred {
                if !matches!(reply.disposition, DeferredOffline | LegacyUnverified) { continue; }
                let mut parent = &reply.bound_key;
                if parent == id { continue; }
                while blocked.insert(parent) {
                    let Some(next) = deferred.get(parent) else { break; };
                    parent = &next.bound_key;
                }
            }
            // Old answers share their parent's blockers. A fresh answer can select
            // a manual draft, but cannot skip a blocked technical change.
            let blocked_parent = match old {
                Some(r) => blocked.contains(&r.bound_key)
                    || target.as_ref().is_some_and(|parent| blocked.contains(parent)),
                None => target.as_ref().is_some_and(|parent| blocked.contains(parent)
                    && deferred.iter().any(|(id, r)| id != parent && &r.bound_key == parent
                        && matches!(r.disposition, DeferredTechnical | DeferredQuota))),
            };
            if blocked.contains(&m.email_id) || blocked_parent {
                let (bound, state) = old.map_or_else(|| (key.to_owned(), DeferredTechnical),
                    |r| (r.bound_key.clone(), r.disposition));
                self.hold(m, &bound, state,
                    "另有待核对的回复，已暂停自动恢复。请直接回复要续办的原信。", save)?;
                return Ok(None);
            }
        }
        let old_parent = old
            .filter(|r| r.bound_key != m.email_id && !self.persisted.processed_email_ids.contains(&r.bound_key))
            .map(|r|r.bound_key.clone());
        if !complete && !needs_model {
            // Leave related local replies unread so they can still complete offline.
            if target.is_some() || has_reply || !states.is_empty() || !m.in_reply_to.is_empty() || !m.references.is_empty()
                || crate::parser::normalize_reply_subject(&m.subject) != m.subject.trim()
                || m.uncertain_origin || local.cancel
                || !matches!(local.outcome, Outcome::Work(d) if d.pending_slot.is_none() && d.request.action == Action::Dispatch) {
                return Ok(None);
            }
        }
        if (!complete && needs_model) || (target.is_some() && prior.is_none()) || (target.is_none() && old_parent.is_some()) {
            if !self.persisted.deferred_mail.contains_key(&m.email_id) {
                self.hold(m,key,DeferredTechnical,"等待完整取回原信、附件及相关回复",save)?;
            }
            return Ok(None);
        }
        Ok(Some(prior))
    }

    fn provisional(&mut self, source: &Source, prior: Option<&Draft>, result: &mut Interpretation,
        has_reply: bool, save: impl Copy + Fn(&PersistedState)->Result<(),String>) -> Result<Option<ReadyMail>,String> {
        let Outcome::Work(d) = &result.outcome else {return Ok(None)};
        if d.pending_slot.is_some() || source.uncertain_origin { return Ok(None); }
        let recovering = d.request.chain_seen_ids.iter().any(|id|self.persisted.deferred_mail.contains_key(id));
        let pending_change = self.persisted.deferred_mail.values().any(|r| r.bound_key == d.chain_key);
        if !recovering && !has_reply && !pending_change { return Ok(None); }
        if result.cancel {
            self.cancel(prior,&ids(source),false,save)?;
            result.cancel = false;
        }
        if self.persisted.deferred_mail.get(&source.email_id).is_some_and(|r| r.bound_key != d.chain_key) {
            self.hold(source, &d.chain_key, DeferredTechnical, "等待核对本轮回复",save)?;
        }
        // A direct answer selects one draft. Keep other manual items separate,
        // but never waive a technical change or a reply arriving later in this poll.
        let mut other_manual = HashSet::new();
        if prior.is_some_and(|p| p.chain_key == d.chain_key) && source.email_id != d.chain_key
            && !self.persisted.deferred_mail.contains_key(&source.email_id) {
            for (id, r) in &self.persisted.deferred_mail {
                if r.bound_key == d.chain_key && matches!(r.disposition, DeferredOffline | LegacyUnverified) {
                    other_manual.insert(id.clone());
                }
            }
        }
        self.pending(d.clone(),None);
        Ok(Some(ReadyMail { source: source.clone(), prior: prior.cloned(), draft: d.clone(), other_manual }))
    }

    fn confirm(&mut self, item: &ReadyMail, complete: bool, online: bool) -> bool {
        let d = &item.draft;
        let Some(pos) = self.pending_mail.iter().position(|p|p.submission_token.is_none()
            && p.draft.chain_key == d.chain_key && p.draft.pending_slot.is_none()
            && p.draft.request.chain_seen_ids == d.request.chain_seen_ids) else { return false };
        self.pending_mail.remove(pos);
        for id in &d.request.chain_seen_ids { self.reported_failed_email_ids.remove(id); }
        let local = d.request.fallback_audit.is_none()
            && !self.persisted.deferred_mail.contains_key(&item.source.email_id);
        complete && (online || local)
            && !d.request.chain_seen_ids.iter().any(|id| self.persisted.processed_email_ids.contains(id)
                || self.persisted.cancelled_email_ids.contains(id) || self.known_dispatch(id))
            && !self.persisted.deferred_mail.iter().any(|(id,r)|r.bound_key == d.chain_key
                && !d.request.chain_seen_ids.contains(id) && !item.other_manual.contains(id))
    }
}

impl AppController {
    pub(super) async fn receive_poll(&self, out: mail::PollOutcome, mode: SemanticMode) -> (usize,usize,Vec<String>) {
        Self::receive_poll_with(
            &self.inner, out, || mode == SemanticMode::Online && router::get_llm_parser_fallback_enabled(),
            semantic_router::pause_reason, config::save_state,
            Self::invoke_mail_model,
            |source, prior, result| self.apply_mail(source, prior, result),
            || self.emit_snapshot(),
        ).await
    }

    async fn receive_poll_with<Fut: std::future::Future<Output = Result<semantic_router::SemanticOutput, String>>>(
        inner: &Mutex<SharedInner>,
        mut out: mail::PollOutcome,
        online: impl Fn() -> bool,
        pause: impl Fn() -> Option<String>,
        save: impl Copy + Fn(&PersistedState) -> Result<(), String>,
        mut invoke: impl FnMut(String, String) -> Fut,
        apply: impl Fn(Source, Option<&Draft>, Interpretation) -> Result<bool, String>,
        snapshot: impl Fn(),
    ) -> (usize, usize, Vec<String>) {
        let mut accepted = 0;
        let mut failed = 0;
        let referenced = match inner.lock().unwrap().begin_poll(&mut out,save) {
            Ok(ids) => ids,
            Err(e) => {
                out.warnings.push(e);
                return (0,1,out.warnings);
            }
        };
        let mut ready = vec![];
        let complete = out.incomplete_uids.is_empty();
        let mut reconciled = complete;
        for route in out.emails {
            let Some(source) = route.source().cloned() else {continue};
            let current = SemanticMode::select(online());
            let has_reply = referenced.contains(&source.email_id);
            let prepared = inner.lock().unwrap().prepare_incoming(&route,current,complete,has_reply,
                pause().as_deref(),save);
            let prior = match prepared {
                Ok(Some(p)) => p,
                Ok(None) => continue,
                Err(e) => { reconciled=false; failed+=1; out.warnings.push(e); continue; }
            };
            let states = related_states(&inner.lock().unwrap(), &source, prior.as_ref());
            let model = dispatch_fallback::resolve_fallback_model(&router::get_semantic_router_config());
            let mut result = MailDispatchCoordinator::interpret(
                route, prior.as_ref(), &states, &model, current, &mut invoke,
            ).await;
            let provisional = inner.lock().unwrap().provisional(&source,prior.as_ref(),&mut result,
                has_reply,save);
            match provisional {
                Ok(Some(item)) => { ready.push(item); continue; }
                Ok(None) => (),
                Err(e) => { reconciled=false; failed+=1; out.warnings.push(e); continue; }
            }
            let id = source.email_id.clone();
            // Rebuilding the same pending draft after restart is not a new failure.
            let old_token = inner.lock().unwrap().persisted.mail_notices.iter()
                .find(|n| n.chain_key == id).map(|n| n.token.clone());
            match apply(source,prior.as_ref(),result) {
                Ok(true) => accepted+=1,
                Ok(false) => (),
                Err(e) => {
                    let g = inner.lock().unwrap();
                    if old_token.is_some_and(|token| g.persisted.mail_notices.iter()
                        .any(|n| n.chain_key == id && n.token == token && n.summary.lines().nth(1) == Some(e.as_str())))
                        && g.reported_failed_email_ids.contains(&id) {
                        continue;
                    }
                    if !g.persisted.deferred_mail.contains_key(&id) && !g.reported_failed_email_ids.contains(&id) {
                        reconciled = false;
                    }
                    failed+=1;
                    out.warnings.push(e);
                }
            }
        }
        for item in ready {
            let can_resume = online() && pause().is_none();
            if !inner.lock().unwrap().confirm(&item,reconciled,can_resume) {continue;}
            let result = Interpretation { cancel:false, outcome: Outcome::Work(item.draft) };
            match apply(item.source,item.prior.as_ref(),result) {
                Ok(true) => accepted+=1,
                Ok(false) => (),
                Err(e) => {failed+=1;out.warnings.push(e);}
            }
        }
        if let Err(e)=inner.lock().unwrap().aliases(out.aliases,out.newly_seen_ids,save) {
            out.warnings.push(e);
        }
        if !referenced.is_empty() || failed > 0 || !inner.lock().unwrap().persisted.deferred_mail.is_empty() {
            snapshot();
        }
        (accepted,failed,out.warnings)
    }

    #[cfg(test)]
    pub(super) async fn receive_mail(&self, route: Route, mode: SemanticMode) -> Result<bool,String> {
        let Some(source) = route.source().cloned() else {return Ok(false)};
        let prior = self.inner.lock().unwrap().previous(&source).cloned();
        let states = related_states(&self.inner.lock().unwrap(), &source, prior.as_ref());
        let model = dispatch_fallback::resolve_fallback_model(&router::get_semantic_router_config());
        let result = MailDispatchCoordinator::interpret(
            route, prior.as_ref(), &states, &model, mode, Self::invoke_mail_model,
        ).await;
        self.apply_mail(source,prior.as_ref(),result)
    }

    async fn invoke_mail_model(sys: String, user: String) -> Result<semantic_router::SemanticOutput, String> {
        // The switch can change during the first attempt's timeout.
        if !router::get_llm_parser_fallback_enabled() {
            return Err("Disabled：邮件语义已关闭".to_owned());
        }
        let model = dispatch_fallback::resolve_fallback_model(&router::get_semantic_router_config());
        let response = dispatch_fallback::call_gemini_fallback_raw(&sys, &user).await?;
        append_poller_log_lines(&[format!(
            "邮件语义理解 requested_model={model} actual_model={} finish_reason={}",
            response.actual_model.as_deref().unwrap_or("执行端未提供"),
            response.finish_reason.as_deref().unwrap_or("unknown")
        )]);
        Ok(response)
    }
    pub(super) fn apply_mail(
        &self,
        m: mail::FailedDispatchEmail,
        prior: Option<&Draft>,
        result: Interpretation,
    ) -> Result<bool, String> {
        // Notifications and pending drafts have no committed task log.
        if let Some(audit) = result.outcome.audit() {
            if !matches!(&result.outcome, Outcome::Work(d) if d.pending_slot.is_none()) {
                append_poller_log_lines(&[format!(
                    "邮件语义理解 {} {}",
                    m.email_id, audit.validation_result
                )]);
            }
        }
        let mut g = self.inner.lock().unwrap();
        let accepted = accept(
            &mut g,
            m,
            prior,
            result,
            &config::resolve_data_dir(),
            config::save_state,
        );
        drop(g);
        self.emit_snapshot();
        let (sid, token, revision, immediate, queue) = match accepted? {
            Acceptance::Settled => return Ok(false),
            Acceptance::Reserved(p) => {
                self.flush_task_log_file(&p.task.task_id);
                self.schedule_mail(p, None);
                return Ok(true);
            }
            Acceptance::Queued {
                sid,
                token,
                revision,
                immediate,
                queue,
            } => (sid, token, revision, immediate, queue),
        };
        let slot = if immediate {
            self.session_locks.enqueue_immediate(&sid)
        } else {
            self.session_locks.enqueue(&sid)
        };
        let yield_after = queue && matches!(slot, SessionAcquireResult::Queued(_));
        if yield_after {
            *self
                .inner
                .lock()
                .unwrap()
                .yield_after_step
                .entry(sid.clone())
                .or_default() += 1
        }
        let c = self.clone();
        tauri::async_runtime::spawn(async move {
            let _held = match slot {
                SessionAcquireResult::Immediate(g) => g,
                SessionAcquireResult::Queued(w) => w.wait().await,
            };
            let job = {
                let mut g = c.inner.lock().unwrap();
                if yield_after {
                    if let Some(n) = g.yield_after_step.get_mut(&sid) {
                        *n = n.saturating_sub(1);
                        if *n == 0 {
                            g.yield_after_step.remove(&sid);
                        }
                    }
                }
                let chain = g
                    .pending_mail
                    .iter()
                    .find(|p| p.submission_token.as_ref() == Some(&token))
                    .map(|p| p.draft.request.chain_seen_ids.clone())
                    .unwrap_or_default();
                let job = submit(
                    &mut g,
                    &sid,
                    &token,
                    revision.as_deref(),
                    &config::resolve_data_dir(),
                    |db| {
                        #[cfg(test)]
                        mail_recovery::tests::inject_save_failure(true)?;
                        config::save_state(db)
                    },
                );
                if !chain.is_empty() {
                    cleanup(&g, if job.is_err() { &chain } else { &[] });
                }
                job
            };
            if job.is_err() {
                c.emit_snapshot();
            }
            if matches!(job, Err(SubmitError::Storage(_))) {
                drop(_held);
                c.schedule_suspended_recovery(sid);
                return;
            }
            if let Ok(Some(Job {
                p,
                allowed,
                trigger,
            })) = job
            {
                let _running = SessionRunningGuard::acquire(c.clone(), sid.clone());
                c.emit_snapshot();
                c.execute_unified_job(p, allowed, Some(trigger), false, None).await;
            }
            c.resume_suspended_email_task(&sid).await;
        });
        Ok(true)
    }
    #[cfg(test)]
    pub(super) fn enqueue_task(&self, task: DispatchTask) -> Result<(), String> {
        let req = MailExecutionRequest {
            sender: String::new(),
            title: None,
            unnumbered: false,
            max_rounds: None,
            action: Action::Dispatch,
            chain_seen_ids: vec![task.email_id.clone()],
            task,
            takeover_request: None,
            independent_steps: true,
            fallback_audit: None,
        };
        let p = {
            let mut g = self.inner.lock().unwrap();
            if g.persisted.processed_email_ids.contains(&req.task.email_id) {
                return Ok(());
            }
            reserve(
                &mut g,
                &req,
                &mut Staging::open(&config::resolve_data_dir())?,
                config::save_state,
            )?
        };
        self.schedule_mail(p, None);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::overhaul_tests::incoming;

    async fn interpret_for_test(g: &SharedInner, mut route: mail::RoutedDispatchEmail, references: &[&str],
        prior: Option<&Draft>, mode: SemanticMode, response: serde_json::Value) -> Interpretation {
        let states = if let mail::RoutedDispatchEmail::Incoming(m) = &mut route {
            m.references = references.iter().map(|id| id.to_string()).collect();
            related_states(g, m, prior)
        } else { vec![] };
        MailDispatchCoordinator::interpret(route,prior,&states,"test",mode,|_,_| async {
            Ok(semantic_router::SemanticOutput { actual_model:None, content:response.to_string(),
                finish_reason:Some("stop".into()) })
        }).await
    }

    fn work(result: Interpretation) -> Draft {
        match result.outcome {
            Outcome::Work(d) => d,
            Outcome::TechnicalUnavailable(e) => panic!("{e}"),
            _ => panic!("expected work"),
        }
    }

    fn accept_for_test(g: &mut SharedInner, d: Draft) -> Option<PausedTaskState> {
        let result = Interpretation { cancel:false, outcome:Outcome::Work(d.clone()) };
        match accept(g,d.source,None,result,Path::new(env!("CARGO_MANIFEST_DIR")),|_|Ok(())).unwrap() {
            Acceptance::Reserved(p) => Some(p),
            Acceptance::Settled => None,
            _ => panic!("unexpected followup"),
        }
    }

    #[tokio::test]
    async fn same_number_fresh_dispatch_retains_session_and_late_receipt_only_matches_a() {
        for mode in [SemanticMode::Disabled, SemanticMode::Online] {
            let mut g = SharedInner::default();
            let envelope = "[HARNESS] T897 DISPATCH";
            let mut launches = vec![];
            for (n,goal) in [(31,"先核对"),(32,"再检查")] {
                let raw = format!("步骤：1. GPT：{goal}\n准入：GPT");
                let response = serde_json::json!({"action":if n == 32 {"followup"} else {"dispatch"},
                    "intent_note":"办理","steps":[{"source_line":1}]});
                let d = work(interpret_for_test(&g,incoming(n,envelope,&raw),&[],None,mode,response).await);
                assert_eq!(d.request.action, Action::Dispatch);
                assert_eq!(d.pending_slot,None,"{}",d.source.error);
                let p = accept_for_test(&mut g,d.clone()).unwrap();
                assert_eq!(p.task.steps[0].instruction,goal);
                assert!(accept_for_test(&mut g,d.clone()).is_none());
                g.persisted.processed_email_ids.clear();
                assert!(accept_for_test(&mut g,d).is_none());
                assert!(mail_recovery::claim(&mut g.persisted,&p,|_|Ok(())).unwrap().is_some());
                assert!(mail_recovery::claim(&mut g.persisted,&p,|_|panic!()).unwrap().is_none());
                if n == 31 {
                    let r = &mut g.persisted.tasks[0];
                    r.paused_state = Some(p.clone());
                    r.status = TaskStatus::Paused;
                    let same = begin_paused_takeover(r,&p.session_id).unwrap();
                    assert_eq!(same.task.email_id, "<31>");
                    assert_eq!(mobile::origin(r,Some(&same.task)),mobile::Origin::MailDone);
                    r.status = TaskStatus::Completed;
                }
                launches.push(p);
            }
            let [a,b] = &launches[..] else {panic!()};
            assert_eq!(a.session_id,b.session_id);
            assert_ne!(dispatch_done_message_id(&a.task),dispatch_done_message_id(&b.task));
            assert_eq!(g.persisted.sessions.len(),1);
            assert_eq!(g.persisted.tasks.len(),1);
            let r = &mut g.persisted.tasks[0];
            assert_eq!(r.batches.len(),2);
            let delivery = |p:&PausedTaskState| -> PendingDoneEmail {
                serde_json::from_value(serde_json::json!({"subject":"[HARNESS] T897 DONE",
                    "reply_to":"a@example.org", "body":"结果", "session_id":p.session_id,
                    "dispatch_email_id":p.task.email_id})).unwrap()
            };
            r.pending_done = Some(delivery(b));
            Batch::delivery(r,&delivery(b),"sending");
            apply_done_receipt(r,&delivery(a),"sent",|_|panic!("late A touched B"));
            assert_eq!(serde_json::json!(r.batches)[0]["delivery"],"sent");
            assert_eq!(serde_json::json!(r.batches)[1]["delivery"],"sending");
            assert_eq!(r.pending_done.as_ref().unwrap().dispatch_email_id.as_deref(),Some("<32>"));
            apply_done_receipt(r,&delivery(b),"sent",finish_marked_done);
            assert!(r.pending_done.is_none());
        }
    }

    #[tokio::test]
    async fn legacy_marker_can_identify_a_replay_without_blocking_a_new_dispatch() {
        for mode in [SemanticMode::Disabled, SemanticMode::Online] {
            let (mut g, _) = setup();
            let r = &mut g.persisted.tasks[0];
            r.status = TaskStatus::Interrupted;
            r.paused_state = None;
            r.batches.clear();
            g.persisted.sent_done_tasks.insert("T103".into(), DoneSentRecord {
                task_id: "T103".into(), subject: "[HARNESS] T103 DONE".into(),
                via: "smtp".into(), sent_at: "old".into(), message_id: None,
                dispatch_email_id: Some("<71>".into()),
            });
            for id in [71, 72] {
                let d = work(interpret_for_test(&g,
                    incoming(id, "[HARNESS] T103 DISPATCH", "步骤：1. GPT：核对原件\n准入：Gemini"),
                    &[], None, mode, serde_json::json!({"intent_note":"办理","action":"dispatch"})).await);
                if id == 71 {
                    assert!(accept_for_test(&mut g,d).is_none());
                    assert!(g.persisted.tasks[0].batches.is_empty());
                    g.persisted.sent_done_tasks.get_mut("T103").unwrap().dispatch_email_id = None;
                } else {
                    let p = accept_for_test(&mut g,d).unwrap();
                    assert_eq!(p.task.email_id, "<72>");
                    assert_eq!(p.task.allowed_agents, Some(g.persisted.sessions[0].allowed_agents.clone()));
                    assert_eq!(p.session_id, "session");
                    assert_eq!(g.persisted.tasks[0].batches.len(), 1);
                }
            }
        }
    }

    #[tokio::test]
    async fn unnumbered_dispatch_fills_one_step_and_answers_keep_the_original_identity() {
        for mode in [SemanticMode::Disabled, SemanticMode::Online] {
            let mut g = SharedInner::default();
            let response = serde_json::json!({"intent_note":"办理","action":"dispatch","task":"核对文件"});
            let result = interpret_for_test(&g,incoming(41,"请办理","任务：核对文件"),&[],None,mode,response).await;
            if mode == SemanticMode::Disabled {
                assert!(matches!(result.outcome, Outcome::TechnicalUnavailable(_)));
                continue;
            }
            let d = work(result);
            assert_eq!(d.pending_slot,None,"{}",d.source.error);
            assert_eq!(d.request.task.steps.len(),1);
            assert!(!d.request.independent_steps);
            let p = accept_for_test(&mut g,d.clone()).unwrap();
            assert_eq!(p.task.task_id,"M1-41");
            assert!(accept_for_test(&mut g,d).is_none());
            assert!(p.task.steps[0].model.is_some() && p.task.steps[0].effective_effort.is_some());
            for (n,action,body) in [(42,"followup","任务：继续核对"),(43,"takeover","操作：接手\n接手Agent：GPT")] {
                let r = work(interpret_for_test(&g,incoming(n,"Re: 请办理",body),&["<41>"],None,mode,
                    serde_json::json!({"intent_note":"办理","action":action,"agent":"GPT"})).await);
                assert_eq!(r.request.task.task_id,"M1-41");
                assert_ne!(r.request.action,Action::Dispatch);
            }
            let mut other = g.persisted.tasks[0].clone();
            other.task_id = "M1-99".into();
            g.persisted.tasks.push(other);
            let r = work(interpret_for_test(&g,incoming(44,"Re: 请办理","任务：继续"),&["<41>"],None,mode,
                serde_json::json!({"intent_note":"办理","action":"followup"})).await);
            assert_eq!(r.pending_slot,Some(Slot::TaskId));
        }
        let g = SharedInner::default();
        let mode = SemanticMode::Online;
        let d = work(interpret_for_test(&g,incoming(45,"委托","任务：检查\n步骤："),&[],None,mode,
            serde_json::json!({"intent_note":"办理","action":"dispatch","task":"检查"})).await);
        assert_eq!(d.pending_slot,Some(Slot::Steps));
        let r = work(interpret_for_test(&g,incoming(46,"Re: 委托","步骤：1. GPT：核对"),&[],Some(&d),mode,
            serde_json::json!({"intent_note":"办理","action":"dispatch","prior_draft":"answer","steps":[{"source_line":1}]})).await);
        assert_eq!(r.pending_slot,None,"{}",r.source.error);
        assert_eq!(r.request.task.task_id,"M1-45");
        assert_eq!(r.request.task.email_id,"<45>");
        assert_eq!(r.request.chain_seen_ids,["<45>","uid:1:45","<46>","uid:1:46"]);
    }

    #[tokio::test]
    async fn omitted_steps_follow_the_decided_action_and_corrections_keep_identity() {
        for mode in [SemanticMode::Disabled, SemanticMode::Online] {
            let (g, _) = setup();
            let subject = "[HARNESS] T103 DISPATCH";
            let interpret = async |id, body: &str, action: &str| {
                interpret_for_test(&g, incoming(id, subject, body), &[], None, mode,
                    serde_json::json!({"action":action,"intent_note":if action == "notify" {"知会"} else {"办理"}})).await
            };
            let follow = interpret(61,"任务：再核对一项","followup").await;
            let note = interpret(63,"任务：核对，暂存\n要求：仅记录，不必执行","notify").await;
            if mode == SemanticMode::Disabled {
                assert!(matches!(follow.outcome, Outcome::TechnicalUnavailable(_)));
                assert!(matches!(note.outcome, Outcome::TechnicalUnavailable(_)));
                continue;
            }
            let mut follow = work(follow);
            assert_eq!(follow.request.action, Action::Followup);
            assert!(follow.request.task.steps.is_empty());
            let mut takeover = work(interpret(62,"操作：接手\n要求：沿用设置","takeover").await);
            assert!(takeover.pending_slot.is_none());
            assert_eq!(takeover.request.action, Action::Takeover);
            for req in [&mut follow.request, &mut takeover.request] {
                let mut p = g.persisted.tasks[0].paused_state.clone().unwrap();
                let before = p.task.steps.clone();
                extend_resume(&mut p, req, &AgentKind::all(), &g.capabilities, false).unwrap();
                assert_eq!(p.task.email_id, "original-id");
                assert_eq!(p.task.steps.len(), 2);
                assert_eq!(p.task.steps[0].model, before[0].model);
                assert_eq!(p.task.steps[0].requested_effort(), before[0].requested_effort());
                assert_eq!(p.task.steps[1], before[1]);
            }
            assert!(matches!(note.outcome, Outcome::Notify(_)));
            let d = work(interpret_for_test(&g, incoming(64,"[HARNESS] T604 DISPATCH","任务：检查\n返回文件：无效路径"),
                &[], None, mode, serde_json::json!({"action":"dispatch","intent_note":"办理"})).await);
            assert!(matches!(d.pending_slot, Some(Slot::File(_))));
            let fixed = work(interpret_for_test(&g, incoming(65,"Re: [HARNESS] T604 DISPATCH","返回文件：无"),
                &["<64>"], Some(&d), mode,
                serde_json::json!({"action":"dispatch","intent_note":"补答","prior_draft":"answer"})).await);
            assert!(fixed.pending_slot.is_none(), "{}",fixed.source.error);
            assert!(!fixed.request.independent_steps);
            assert_eq!(fixed.request.task.email_id, "<64>");
            assert!(fixed.request.task.clear_return_files);
        }
    }

    #[tokio::test]
    async fn record_only_or_unresolved_reply_never_infers_work() {
        let g = SharedInner::default();
        for mode in [SemanticMode::Online, SemanticMode::Disabled] {
            let result = interpret_for_test(&g,incoming(50,"资料","任务：核对表\n要求：仅记录，无需执行"),
                &[],None,mode,serde_json::json!({"intent_note":"知会","action":"notify"})).await;
            let answer = interpret_for_test(&g,incoming(51,"Re: 资料","任务：继续"),
                &[],None,mode,serde_json::json!({"intent_note":"办理","action":"followup"})).await;
            if mode == SemanticMode::Disabled {
                assert!(matches!(result.outcome, Outcome::TechnicalUnavailable(_)));
                assert!(matches!(answer.outcome, Outcome::TechnicalUnavailable(_)));
                continue;
            }
            assert!(matches!(result.outcome,Outcome::Notify(_)));
            let answer = work(answer);
            assert_eq!(answer.pending_slot,Some(Slot::TaskId));
            assert!(answer.request.task.steps.is_empty());
            let conflict = work(interpret_for_test(&g,incoming(52,"[HARNESS] T200 DISPATCH","任务编号：T201\n任务：检查"),
                &[],None,mode,serde_json::json!({"intent_note":"办理","action":"dispatch"})).await);
            assert_eq!(conflict.pending_slot,Some(Slot::TaskId));
        }
    }

    #[test]
    fn takeover_defaults_are_per_member_and_keep_the_raw_effort() {
        let (g,d) = setup();
        let mut caps = capabilities::default_capabilities();
        let gemini = caps.iter_mut().find(|c| c.agent == AgentKind::Gemini).unwrap();
        gemini.model_efforts.insert("limited".into(),vec!["medium".into(),"high".into(),"max".into()]);
        let saved = router::resolve_effort_and_model(AgentKind::Gemini,None);
        for (agent,model,effort) in [
            (AgentKind::Gpt,None,None), (AgentKind::Gemini,None,None),
            (AgentKind::Gemini,Some("limited"),Some("xhigh")),
        ] {
            let mut p = g.persisted.tasks[0].paused_state.clone().unwrap();
            let mut req = d.request.clone();
            req.action = Action::Takeover;
            req.task.description = "只补本段".into();
            req.takeover_request = Some(dispatch_fallback::TakeoverRequest {
                step_index: Some(1),agent:Some(agent),model:model.map(str::to_owned),effort:effort.map(str::to_owned),
            });
            let before = p.task.steps.clone();
            extend_resume(&mut p,&mut req,&AgentKind::all(),&caps, false).unwrap();
            assert_eq!(p.task.steps[1], before[1]);
            let step = &p.task.steps[0];
            assert_eq!(step.instruction.matches("只补本段").count(),1);
            assert_eq!(step.agent,agent);
            if agent == AgentKind::Gpt {
                assert_eq!(step.model,before[0].model);
                assert_eq!(step.requested_effort(),before[0].requested_effort());
                assert_eq!(step.effective_effort,before[0].effective_effort);
            } else if model.is_none() {
                assert_eq!(step.model,saved.1);
                assert_ne!(step.model,before[0].model);
                assert_eq!(step.requested_effort(),saved.0.as_deref().unwrap());
            } else {
                assert_eq!(step.model.as_deref(),Some("limited"));
                assert_eq!(step.requested_effort(),"xhigh");
                assert_eq!(step.effective_effort.as_deref(),Some("high"));
            }
        }
    }

    pub(super) fn setup() -> (SharedInner, Draft) {
        let mut g = SharedInner::default();
        let mut r = super::super::overhaul_tests::paused_record();
        let p = r.paused_state.as_ref().unwrap();
        r.batches.push(Batch::new(
            "session",
            "trigger",
            &p.task.email_id,
            &p.task.steps,
            false,
        ));
        g.persisted.tasks.push(r);
        g.persisted.sessions.push(serde_json::from_value(serde_json::json!({
            "id":"session","title":"T103","allowed_agents":["Gpt","Gemini"],"created_at":"a","updated_at":"b","messages":[]
        })).unwrap());
        let mut o = mail::PollOutcome::default();
        let raw="From: a@example.org\r\nSubject: [HARNESS] T103 DISPATCH\r\nMessage-ID: <b>\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n添两步";
        g.filter().accept(1, 2, raw.as_bytes(), &mut o).unwrap();
        let mail::RoutedDispatchEmail::Incoming(mut m) = o.emails.pop().unwrap() else {
            panic!()
        };
        m.supplemented_ids = vec!["<a>".into(), "uid:1:1".into()];
        let task = crate::parser::parse_dispatch_body(
            "步骤：1. GPT：补图\n2. Gemini：独立审查结果\n返回文件：D:\\回单.md",
            Some("T103"),
            None,
            "<b>",
        )
        .unwrap();
        let mut d = Draft::explicit(m, task);
        d.request.action = Action::Followup;
        (g, d)
    }
    #[test]
    fn unpaused_takeover_is_final_even_if_status_changed_while_queued() {
        for queued in [false, true] {
            let (mut g, mut d) = setup();
            d.request.action = Action::Takeover;
            g.persisted.tasks[0].status = TaskStatus::Running;
            let root = Path::new(env!("CARGO_MANIFEST_DIR"));
            if queued {
                g.pending(d.clone(), Some("attempt".into()));
                assert!(matches!(submit(&mut g,"session","attempt",Some("old"),root,|_|Ok(())),
                    Err(SubmitError::Business(e)) if e.contains("未暂停")));
            } else {
                d.pending_slot = Some(Slot::TakeoverStep);
                let m = d.source.clone();
                let result = Interpretation {cancel:false, outcome:Outcome::Work(d)};
                assert!(matches!(accept(&mut g,m,None,result,root,|_|Ok(())),Err(e) if e.contains("未暂停")));
            }
            assert!(g.pending_mail.is_empty() && g.persisted.mail_notices.is_empty());
            assert!(g.persisted.processed_email_ids.contains("<b>"));
            let msg=&g.persisted.sessions[0].messages.last().unwrap().content;
            assert!(msg.contains("未暂停") && !msg.ends_with('\n') && !msg.contains("待补"));
        }
    }

    #[test]
    fn earlier_queued_mail_cannot_take_a_later_user_pause() {
        let (mut g, d) = setup();
        let before = serde_json::to_value(&g.persisted.tasks).unwrap();
        g.pending(d, Some("queued-before-pause".into()));
        let result = submit(&mut g, "session", "queued-before-pause", None,
            Path::new(env!("CARGO_MANIFEST_DIR")), |_| Ok(()));
        assert!(matches!(result, Err(SubmitError::Business(reason)) if reason.contains("排队期间任务已变化")));
        assert_eq!(serde_json::to_value(&g.persisted.tasks).unwrap(), before);
        assert!(g.persisted.processed_email_ids.is_empty());
    }

    #[test]
    fn cancellation_and_replacement_have_separate_receipts() {
        for order in ["cancel", "commit", "failed"] {
            for only in [true, false] {
                let (mut g, d) = setup();
                let seen = mobile::revision(&g.persisted.tasks[0], &g.persisted.sessions[0]);
                g.pending(d.clone(), Some("old".into()));
                g.pending(d.clone(), Some("new".into()));
                let root = Path::new(env!("CARGO_MANIFEST_DIR"));
                assert!(submit(&mut g, "session", "old", None, root, |_| panic!())
                    .unwrap()
                    .is_none());
                if order == "failed" {
                    assert!(
                        submit(&mut g, "session", "new", Some(&seen), root, |_| Err("disk".into()))
                            .is_err()
                    );
                    assert_eq!(g.persisted.tasks[0].status, TaskStatus::Paused);
                    assert!(g.reported_failed_email_ids.contains("<a>"));
                } else if order == "commit" {
                    let j = submit(&mut g, "session", "new", Some(&seen), root, |_| Ok(()))
                        .unwrap()
                        .unwrap();
                    assert_eq!(j.p.task.email_id, "original-id");
                    assert_eq!(j.p.task.steps.len(), 4);
                    assert!(j.p.review_step_indices.contains(&4));
                    assert_eq!(j.p.completed_outputs.len(), 1);
                    let r = &mut g.persisted.tasks[0];
                    for s in &j.p.task.steps[2..] {
                        Batch::index(
                            r,
                            &j.p.task,
                            "session",
                            s,
                            &format!("reply{}", s.index),
                            None,
                        )
                    }
                    let b = serde_json::to_value(&r.batches[0]).unwrap();
                    assert_eq!(b["steps"][2]["reply"], "reply3");
                    assert_eq!(b["steps"][3]["reply"], "reply4");
                    assert_eq!(b["explicit_files"], true);
                }
                let reply = vec!["<c>".to_string(), "uid:1:3".into()];
                g.cancel(Some(&d), &reply, only, |_| Ok(())).unwrap();
                assert!(submit(&mut g, "session", "new", None, root, |_| panic!())
                    .unwrap()
                    .is_none());
                let mut db: PersistedState =
                    serde_json::from_value(serde_json::to_value(&g.persisted).unwrap()).unwrap();
                mobile::on_restart(&mut db);
                assert_eq!(db.processed_email_ids.contains("<c>"), only);
                assert_eq!(
                    db.cancelled_email_ids.len(),
                    if order == "commit" {
                        0
                    } else if only {
                        6
                    } else {
                        4
                    }
                );
                assert!(
                    g.pending_mail.is_empty()
                        && g.in_flight_email_ids.is_empty()
                        && g.reported_failed_email_ids.is_empty()
                );
                if !only {
                    g.persisted = db;
                    let mut new = d.request.clone();
                    new.task.task_id = "T555".into();
                    new.action = Action::Dispatch;
                    new.task.email_id = "<c>".into();
                    new.chain_seen_ids = reply;
                    let mut staging = Staging::open(root).unwrap();
                    assert!(reserve(&mut g, &new, &mut staging, |_| Err("disk".into())).is_err());
                    assert!(!g.persisted.processed_email_ids.contains("<c>"));
                    assert_eq!(g.persisted.sessions.len(), 1);
                    reserve(&mut g, &new, &mut staging, |_| Ok(())).unwrap();
                    assert_eq!(
                        g.persisted
                            .tasks
                            .iter()
                            .filter(|t| t.task_id == "T555")
                            .count(),
                        1
                    );
                    assert!(g.persisted.processed_email_ids.contains("<c>"))
                }
            }
        }
    }
    #[test]
    fn m1_commit_new_batch_replaces_loop_mode_and_filters_empty_sender() {
        let (mut g, mut d) = setup();
        let r = &mut g.persisted.tasks[0];
        r.status = TaskStatus::Interrupted;
        r.mode = ExecutionMode::Loop;
        d.request.sender.clear();
        let root = resolve_session_workdir_in_state(&g.persisted, "session").unwrap();
        let mut staging = Staging::open(Path::new(env!("CARGO_MANIFEST_DIR"))).unwrap();
        commit(&mut g, "session", d.request, None, &mut staging, |_| Ok(())).unwrap();
        let r = &g.persisted.tasks[0];
        assert_eq!(r.mode, ExecutionMode::Serial);
        let batch = r.batches.last().unwrap();
        assert_eq!(batch.control.root.as_ref(), Some(&root));
        assert_eq!(batch.mail_sender, None);
    }

    #[test]
    fn suspended_commit_peeks_and_consumes_after_save() {
        for explain in [true, false] {
            let (mut g, mut d) = setup();
            let r = &mut g.persisted.tasks[0];
            r.paused_state.as_mut().unwrap().failed_step_pos = 1;
            r.status = TaskStatus::Pending;
            g.suspended_email_tasks.insert("session".into(), vec![r.task_id.clone()]);
            if explain {
                d.request.task.steps.clear();
                d.request.task.description = "只补一条说明".into()
            }
            let mut journal = Staging::open(Path::new(env!("CARGO_MANIFEST_DIR"))).unwrap();
            assert!(commit(
                &mut g,
                "session",
                d.request.clone(),
                None,
                &mut journal,
                |_| Err("disk".into())
            )
            .is_err());
            assert!(g.persisted.processed_email_ids.is_empty());
            assert_eq!(g.suspended_email_tasks["session"][0],g.persisted.tasks[0].task_id);
            assert_eq!(g.persisted.tasks[0].paused_state.as_ref().unwrap().failed_step_pos, 1);
            let job = commit(&mut g, "session", d.request, None, &mut journal, |_| Ok(())).unwrap();
            assert_eq!(job.p.failed_step_pos, 1);
            assert_eq!(job.p.task.steps.len(), if explain { 2 } else { 4 });
            assert_eq!(
                job.p.task.steps[1].instruction.contains("只补一条说明"),
                explain
            );
            assert!(!g.suspended_email_tasks.contains_key("session"))
        }
    }
    #[test]
    fn storage_and_business_rejections_are_cancellable_without_a_receipt() {
        for storage in [true, false] {
            let (mut g, d) = setup();
            g.pending(d.clone(), Some("attempt".into()));
            let seen = mobile::revision(&g.persisted.tasks[0], &g.persisted.sessions[0]);
            let result = submit(
                &mut g,
                "session",
                "attempt",
                Some(if storage { &seen } else { "stale" }),
                Path::new(env!("CARGO_MANIFEST_DIR")),
                |_| if storage { Err("disk".into()) } else { Ok(()) },
            );
            assert!(matches!(result, Err(SubmitError::Storage(_))) == storage);
            assert_eq!(g.ephemeral_mail_notices.len(), usize::from(storage));
            assert_eq!(g.persisted.mail_notices.len(), usize::from(!storage));
            assert_eq!(g.notice_view().mail_notices.len(), 1);
            assert!(g.pending_mail[0].submission_token.is_none());
            assert!(g.persisted.processed_email_ids.is_empty());
            g.cancel(Some(&d), &["cancel".into()], true, |_| Ok(()))
                .unwrap();
            assert!(g.persisted.cancelled_email_ids.contains("<b>"));
            assert!(g.pending_mail.is_empty() && g.notice_view().mail_notices.is_empty());
        }
    }
    #[test]
    fn only_matching_threads_and_memory_aliases() {
        let (mut g, d) = setup();
        let mut next = d.source.clone();
        next.subject = "other".into();
        g.pending(d.clone(), None);
        assert!(g.previous(&next).is_none());
        next.subject = format!("Re: {}", d.source.subject);
        assert!(g.previous(&next).is_some());
        next.references.push("done".into());
        g.persisted.processed_email_ids.insert("done".into());
        assert!(g.previous(&next).is_none());
        g.suppressed_technical_email_ids.insert("tech".into());
        g.aliases(
            vec![
                ("tech".into(), "uid:t".into()),
                ("<a>".into(), "uid:a".into()),
            ],
            vec![],
            |_| panic!(),
        )
        .unwrap();
        assert!(
            g.suppressed_technical_email_ids.contains("uid:t")
                && g.reported_failed_email_ids.contains("uid:a")
        );
        assert_eq!(g.persisted.processed_email_ids.len(), 1);
    }
}

#[cfg(test)]
pub(super) mod evaluation;
