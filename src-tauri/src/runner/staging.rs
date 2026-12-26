//! Write-ahead ownership for MIME parts. All mutations run under SharedInner's lock.
use super::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::Write;

#[derive(Serialize, Deserialize, Debug, Clone)]
enum Placement {
    Planned,
    Placed { saved_path: PathBuf },
}

#[derive(Serialize, Deserialize, Debug, Clone)]
struct Entry {
    source_email_id: String,
    part_index: usize,
    content_sha256: String,
    allocated_session_id: String,
    allocated_task_id: String,
    target_dir: PathBuf,
    temp_path: PathBuf,
    target_path: PathBuf,
    state: Placement,
}

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn same_bytes(file: &Path, checksum: &str) -> bool {
    fs::read(file).is_ok_and(|b| hash(&b) == checksum)
}
fn unlink(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}
pub(super) struct Staging {
    index: PathBuf,
    entries: Vec<Entry>,
}
impl Staging {
    pub fn open(root: &Path) -> Result<Self, String> {
        let index = root.join("attachment-staging.json");
        let entries = match fs::read(&index) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| e.to_string())?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![],
            Err(e) => return Err(e.to_string()),
        };
        let mut this = Self { index, entries };
        for i in 0..this.entries.len() {
            let e = &this.entries[i];
            if matches!(e.state, Placement::Planned)
                && e.temp_path.try_exists().map_err(|e| e.to_string())?
                && e.target_path.try_exists().map_err(|e| e.to_string())?
                && same_file::is_same_file(&e.temp_path, &e.target_path)
                    .map_err(|err| err.to_string())?
            {
                this.placed(i)?;
            }
        }
        Ok(this)
    }
    fn save(&self) -> Result<(), String> {
        config::save_json_to(&self.index, &self.entries)
    }
    fn placed(&mut self, i: usize) -> Result<(), String> {
        self.entries[i].state = Placement::Placed {
            saved_path: self.entries[i].target_path.clone(),
        };
        self.save()?;
        unlink(&self.entries[i].temp_path)
    }
    pub fn allocation(&self, t: &DispatchTask) -> Option<String> {
        self.entries
            .iter()
            .find(|e| {
                e.allocated_task_id == t.task_id
                    && t.raw_attachments.iter().any(|a| {
                        a.source_email_id == e.source_email_id && a.part_index == e.part_index
                    })
            })
            .map(|e| e.allocated_session_id.clone())
    }
    fn delivered(db: &PersistedState, e: &Entry) -> bool {
        (db.processed_email_ids.contains(&e.source_email_id)
            && !db.cancelled_email_ids.contains(&e.source_email_id))
            || db
                .tasks
                .iter()
                .flat_map(|t| &t.delivered_attachments)
                .any(|a| Path::new(&a.saved_path) == e.target_path)
    }
    fn discard(&mut self, i: usize, db: &PersistedState) -> Result<(), String> {
        let e = &self.entries[i];
        if let Placement::Placed { saved_path } = &e.state {
            if !Self::delivered(db, e) && same_bytes(saved_path, &e.content_sha256) {
                unlink(saved_path)?;
            }
        }
        unlink(&e.temp_path)?;
        self.entries.remove(i);
        self.save()
    }
    pub fn settle(&mut self, db: &PersistedState, failed: &[String]) -> Result<(), String> {
        for i in (0..self.entries.len()).rev() {
            let e = &self.entries[i];
            if Self::delivered(db, e)
                || db.cancelled_email_ids.contains(&e.source_email_id)
                || failed.contains(&e.source_email_id)
            {
                self.discard(i, db)?;
            }
        }
        Ok(())
    }
    fn place(
        &mut self,
        db: &PersistedState,
        sid: &str,
        id: &str,
        dir: &Path,
        a: &IncomingEmailAttachment,
    ) -> Result<SavedDispatchAttachment, String> {
        let checksum = hash(&a.data);
        let (base, renamed_for_safety) = apply_gmail_attachment_safety_rename(
            &sanitize_dispatch_attachment_filename(&a.file_name),
        );
        let result = |path: &Path| SavedDispatchAttachment {
            original_name: a.file_name.clone(),
            saved_name: path.file_name().unwrap().to_string_lossy().into_owned(),
            saved_path: path.display().to_string(),
            size_bytes: a.data.len() as u64,
            renamed_for_safety,
        };
        if let Some(i) = self
            .entries
            .iter()
            .position(|e| e.source_email_id == a.source_email_id && e.part_index == a.part_index)
        {
            let e = &self.entries[i];
            if let Placement::Placed { saved_path } = &e.state {
                if e.allocated_task_id == id
                    && e.target_dir == dir
                    && e.content_sha256 == checksum
                    && same_bytes(saved_path, &checksum)
                {
                    unlink(&e.temp_path)?;
                    return Ok(result(saved_path));
                }
            }
            self.discard(i, db)?;
        }
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let mut suffix = 0;
        let mut candidate = || loop {
            let path = dir.join(if suffix == 0 {
                base.clone()
            } else {
                candidate_name_with_suffix(&base, suffix)
            });
            suffix += 1;
            if !path.exists() {
                break path;
            }
        };
        let temp = dir.join(format!(".{}.part", next_attachment_id()));
        let i = self.entries.len();
        self.entries.push(Entry {
            source_email_id: a.source_email_id.clone(),
            part_index: a.part_index,
            content_sha256: checksum,
            allocated_session_id: sid.into(),
            allocated_task_id: id.into(),
            target_dir: dir.into(),
            temp_path: temp.clone(),
            target_path: candidate(),
            state: Placement::Planned,
        });
        self.save()?;
        let mut writer = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .map_err(|e| e.to_string())?;
        writer
            .write_all(&a.data)
            .and_then(|_| writer.flush())
            .and_then(|_| writer.sync_all())
            .map_err(|e| e.to_string())?;
        drop(writer);
        loop {
            match fs::hard_link(&temp, &self.entries[i].target_path) {
                Ok(()) => {
                    self.placed(i)?;
                    return Ok(result(&self.entries[i].target_path));
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    self.entries[i].target_path = candidate();
                    self.save()?;
                }
                Err(e) => return Err(e.to_string()),
            }
        }
    }
    pub fn attach(
        &mut self,
        db: &PersistedState,
        sid: &str,
        t: &mut DispatchTask,
    ) -> Result<(), String> {
        if t.raw_attachments.is_empty() {
            return Ok(());
        }
        let dir = resolve_dispatch_attachment_dir_in_state(db, sid, t);
        let mut total = 0u64;
        t.dispatch_attachment_total_count += t.raw_attachments.len();
        for a in std::mem::take(&mut t.raw_attachments) {
            total = total.saturating_add(a.data.len() as u64);
            if total > done_bundle::MAX_DONE_ATTACH_BYTES {
                t.dispatch_attachment_notes
                    .push(format!("附件超出总大小限制，已跳过 {}", a.file_name));
                continue;
            }
            let saved = self.place(db, sid, &t.task_id, &dir, &a)?;
            if saved.renamed_for_safety {
                t.dispatch_attachment_notes
                    .push(format!("安全重命名 {} → {}", a.file_name, saved.saved_name));
            }
            t.dispatch_attachments.push(saved);
        }
        Ok(())
    }
}

#[test]
fn replay_proves_placement_before_cleaning_and_preserves_user_files() {
    let root = std::env::temp_dir().join(next_attachment_id());
    fs::create_dir(&root).unwrap();
    let mut db = PersistedState::default();
    let part = IncomingEmailAttachment {
        source_email_id: "mid".into(),
        part_index: 0,
        file_name: "new.txt".into(),
        mime_type: "text/plain".into(),
        data: b"same".to_vec(),
    };
    let user = root.join("new.txt");
    let temp = root.join(".tmp");
    let mut journal = Staging::open(&root).unwrap();
    journal.entries.push(Entry {
        source_email_id: "mid".into(),
        part_index: 0,
        content_sha256: hash(&part.data),
        allocated_session_id: "s1".into(),
        allocated_task_id: "t".into(),
        target_dir: root.clone(),
        temp_path: temp.clone(),
        target_path: user.clone(),
        state: Placement::Planned,
    });
    journal.save().unwrap();
    fs::write(&temp, &part.data).unwrap();
    fs::write(&user, &part.data).unwrap();
    let mut journal = Staging::open(&root).unwrap();
    let saved = journal.place(&db, "s1", "t", &root, &part).unwrap();
    assert_eq!(saved.saved_name, "new_1.txt");
    assert_eq!(fs::read(&user).unwrap(), part.data);
    let target = root.join("new_1.txt");
    fs::hard_link(&target, &temp).unwrap();
    journal.entries[0].state = Placement::Planned;
    journal.entries[0].temp_path = temp.clone();
    journal.save().unwrap();
    let mut replay = Staging::open(&root).unwrap();
    assert!(matches!(replay.entries[0].state, Placement::Placed { .. }));
    let mut t =
        crate::parser::parse_dispatch_body("步骤：1. GPT：整理", Some("t"), None, "mid").unwrap();
    t.raw_attachments.push(part.clone());
    assert_eq!(replay.allocation(&t).as_deref(), Some("s1"));
    assert_eq!(replay.place(&db, "s1", "t", &root, &part).unwrap(), saved);
    assert!(!root.join("new_2.txt").exists());
    db.processed_email_ids.insert("mid".into());
    Staging::open(&root).unwrap().settle(&db, &[]).unwrap();
    assert_eq!(fs::read(&target).unwrap(), part.data);
    assert!(Staging::open(&root).unwrap().entries.is_empty());
    for p in [target, user, journal.index] {
        fs::remove_file(p).unwrap()
    }
    fs::remove_dir(root).unwrap();
}
