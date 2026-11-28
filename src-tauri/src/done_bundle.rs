use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};

use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use crate::config;
use crate::context;
use crate::models::{DoneEmailAttachment, ProcessEvent, ProcessEventKind};

/// Pack into a zip archive when file count exceeds this threshold.
pub const ZIP_FILE_COUNT_THRESHOLD: usize = 5;
/// Pack into a zip archive when total raw bytes exceed this threshold (5 MB).
pub const ZIP_TOTAL_BYTES_THRESHOLD: u64 = 5 * 1024 * 1024;
/// Hard ceiling for total DONE email attachment bytes (20 MB, leaving margin under Gmail's 25 MB limit).
pub const MAX_DONE_ATTACH_BYTES: u64 = 20 * 1024 * 1024;

const EXCLUDED_REVIEW_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "dist",
    "build",
    "__pycache__",
    ".venv",
    "venv",
    ".next",
    ".cache",
    ".idea",
    ".vscode",
];

const EXCLUDED_REVIEW_BINARY_EXTS: &[&str] = &[
    "exe", "dll", "pdb", "so", "dylib", "rlib", "rmeta", "o", "obj", "lib", "a", "msi", "zip",
    "tar", "gz", "tgz", "7z", "rar", "iso", "dmg", "bin", "wasm",
];

/// Script/executable text extensions blocked by Gmail SMTP (`552 5.7.0 BlockedMessage`),
/// even when nested inside a `.zip` archive. Appending `.txt` preserves full reviewable content
/// while preventing Gmail security rejections (e.g. T035's `.ps1` files inside `review.zip`).
pub const GMAIL_BLOCKED_SCRIPT_EXTS: &[&str] = &[
    "ps1", "psm1", "psd1", "bat", "cmd", "js", "jse", "mjs", "vbs", "vbe", "wsf", "wsh", "hta",
    "sh", "reg", "scr", "pif", "com", "cpl", "jar", "lnk", "chm",
];

fn sanitize_gmail_safe_name(name: &str) -> (String, bool) {
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    if GMAIL_BLOCKED_SCRIPT_EXTS.contains(&ext.as_str()) {
        (format!("{name}.txt"), true)
    } else {
        (name.to_string(), false)
    }
}

#[derive(Debug, Clone)]
pub struct DoneBundleResult {
    pub attachments: Vec<DoneEmailAttachment>,
    /// Human-readable `附件` line for DONE body (e.g. `review.zip（2.1 MB）` or `无`).
    pub attachments_line: String,
    /// Relative/display paths omitted because of the 20 MB cap (listed in DONE body).
    pub omitted_files: Vec<String>,
    /// Non-blocking notes (e.g. skipped unreadable/missing files or cap trimming notice).
    pub notes: Vec<String>,
}

#[derive(Debug, Clone)]
struct ResolvedFile {
    canonical: PathBuf,
    display_path: String,
    zip_entry_name: String,
    file_name: String,
    size_bytes: u64,
}

pub fn format_bytes_human(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.2} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

pub fn done_bundles_dir() -> PathBuf {
    config::resolve_data_dir().join("logs").join("done_bundles")
}

/// Prepare DONE email attachments from an ordered list of raw paths using production thresholds
/// (>5 files or >5 MB -> `review.zip`; max total 20 MB).
pub fn prepare_done_attachments(
    task_id: &str,
    raw_paths: &[String],
    workdir: &Path,
) -> DoneBundleResult {
    prepare_done_attachments_with_limits(
        task_id,
        raw_paths,
        workdir,
        &done_bundles_dir(),
        ZIP_FILE_COUNT_THRESHOLD,
        ZIP_TOTAL_BYTES_THRESHOLD,
        MAX_DONE_ATTACH_BYTES,
    )
}

pub fn prepare_done_attachments_with_limits(
    task_id: &str,
    raw_paths: &[String],
    workdir: &Path,
    zip_output_dir: &Path,
    zip_count_threshold: usize,
    zip_bytes_threshold: u64,
    max_total_bytes: u64,
) -> DoneBundleResult {
    let mut notes = Vec::new();
    let mut renamed_for_gmail: Vec<String> = Vec::new();
    let mut resolved: Vec<ResolvedFile> = Vec::new();
    let mut seen_canonical: HashSet<PathBuf> = HashSet::new();
    let mut used_zip_names: HashSet<String> = HashSet::new();

    let canonical_wd = fs::canonicalize(workdir).ok();

    for raw in raw_paths {
        let trimmed = raw
            .trim()
            .trim_matches(|c| matches!(c, '`' | '"' | '\'' | '<' | '>'));
        if trimmed.is_empty() {
            continue;
        }
        let candidate = resolve_candidate_path(trimmed, workdir);
        if !candidate.exists() {
            notes.push(format!("返回文件不存在，已跳过：{trimmed}"));
            continue;
        }
        if !candidate.is_file() {
            notes.push(format!("返回路径不是文件，已跳过：{trimmed}"));
            continue;
        }
        // Verify readable right now so broken permissions never block DONE sending later
        let meta = match fs::metadata(&candidate) {
            Ok(m) => m,
            Err(e) => {
                notes.push(format!("无法读取返回文件 {trimmed}（{e}），已跳过"));
                continue;
            }
        };
        if File::open(&candidate).is_err() {
            notes.push(format!("无法打开返回文件 {trimmed}，已跳过"));
            continue;
        }
        let canonical = fs::canonicalize(&candidate).unwrap_or(candidate.clone());
        if !seen_canonical.insert(canonical.clone()) {
            continue;
        }

        let orig_file_name = canonical
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file")
            .to_string();
        let (file_name, was_renamed) = sanitize_gmail_safe_name(&orig_file_name);

        let (display_path, base_zip_name_raw) =
            compute_display_and_zip_path(&canonical, canonical_wd.as_deref(), &orig_file_name);
        let (base_zip_name, zip_renamed) = sanitize_gmail_safe_name(&base_zip_name_raw);
        if was_renamed || zip_renamed {
            renamed_for_gmail.push(display_path.clone());
        }
        let zip_entry_name = make_unique_zip_name(&base_zip_name, &mut used_zip_names);

        resolved.push(ResolvedFile {
            canonical,
            display_path,
            zip_entry_name,
            file_name,
            size_bytes: meta.len(),
        });
    }

    if !renamed_for_gmail.is_empty() {
        notes.push(format!(
            "为避免 Gmail 安全策略拦截脚本附件，已为以下附件名追加 .txt 后缀（内容未改动）：{}",
            renamed_for_gmail.join("、")
        ));
    }

    if resolved.is_empty() {
        return DoneBundleResult {
            attachments: Vec::new(),
            attachments_line: "无".to_string(),
            omitted_files: Vec::new(),
            notes,
        };
    }

    let total_raw: u64 = resolved.iter().map(|f| f.size_bytes).sum();
    let should_zip = resolved.len() > zip_count_threshold || total_raw > zip_bytes_threshold;

    // Case 1: attach directly without zipping (<= 5 files, <= 5 MB, and <= max_total_bytes)
    if !should_zip && total_raw <= max_total_bytes {
        let mut attachments = Vec::with_capacity(resolved.len());
        let mut labels = Vec::with_capacity(resolved.len());
        for f in resolved {
            let mime = context::guess_mime_type(&f.file_name, "");
            labels.push(format!(
                "{}（{}）",
                f.display_path,
                format_bytes_human(f.size_bytes)
            ));
            attachments.push(DoneEmailAttachment {
                file_name: f.file_name,
                file_path: f.canonical.display().to_string(),
                mime_type: mime,
                size_bytes: f.size_bytes,
                is_temp: false,
            });
        }
        return DoneBundleResult {
            attachments,
            attachments_line: labels.join("、"),
            omitted_files: Vec::new(),
            notes,
        };
    }

    // Case 2: pack into `review.zip` respecting `max_total_bytes`
    if let Err(e) = fs::create_dir_all(zip_output_dir) {
        notes.push(format!("创建附件打包目录失败（{e}），未附带 zip"));
        return DoneBundleResult {
            attachments: Vec::new(),
            attachments_line: "无".to_string(),
            omitted_files: resolved.into_iter().map(|f| f.display_path).collect(),
            notes,
        };
    }

    let safe_tid = config::sanitize_path_segment(task_id);
    let zip_path = zip_output_dir.join(format!("{safe_tid}_review.zip"));

    // First try packing all resolved files at once
    if let Ok(all_bytes) = build_zip_bytes(&resolved) {
        if all_bytes.len() as u64 <= max_total_bytes {
            match fs::write(&zip_path, &all_bytes) {
                Ok(_) => {
                    let size = all_bytes.len() as u64;
                    return DoneBundleResult {
                        attachments: vec![DoneEmailAttachment {
                            file_name: "review.zip".to_string(),
                            file_path: zip_path.display().to_string(),
                            mime_type: "application/zip".to_string(),
                            size_bytes: size,
                            is_temp: true,
                        }],
                        attachments_line: format!(
                            "review.zip（{}，含 {} 个文件）",
                            format_bytes_human(size),
                            resolved.len()
                        ),
                        omitted_files: Vec::new(),
                        notes,
                    };
                }
                Err(e) => {
                    notes.push(format!("写入 review.zip 失败（{e}），未附带附件"));
                    return DoneBundleResult {
                        attachments: Vec::new(),
                        attachments_line: "无".to_string(),
                        omitted_files: resolved.into_iter().map(|f| f.display_path).collect(),
                        notes,
                    };
                }
            }
        }
    }

    // Exceeds `max_total_bytes`: select highest-priority subset that fits cleanly within cap.
    let mut selected: Vec<ResolvedFile> = Vec::new();
    let mut omitted: Vec<String> = Vec::new();
    let mut best_zip_bytes: Option<Vec<u8>> = None;

    for f in resolved {
        // Quick skip if even solo compressed entry exceeds cap
        let mut trial = selected.clone();
        trial.push(f.clone());
        match build_zip_bytes(&trial) {
            Ok(bytes) if bytes.len() as u64 <= max_total_bytes => {
                selected = trial;
                best_zip_bytes = Some(bytes);
            }
            _ => {
                omitted.push(f.display_path);
            }
        }
    }

    if let Some(zip_bytes) = best_zip_bytes {
        if fs::write(&zip_path, &zip_bytes).is_ok() {
            let size = zip_bytes.len() as u64;
            notes.push(format!(
                "附件总大小超出 {} 上限，已打包前 {} 个高优先级文件，其余 {} 个文件已在正文列出路径",
                format_bytes_human(max_total_bytes),
                selected.len(),
                omitted.len()
            ));
            return DoneBundleResult {
                attachments: vec![DoneEmailAttachment {
                    file_name: "review.zip".to_string(),
                    file_path: zip_path.display().to_string(),
                    mime_type: "application/zip".to_string(),
                    size_bytes: size,
                    is_temp: true,
                }],
                attachments_line: format!(
                    "review.zip（{}，含 {} 个文件）",
                    format_bytes_human(size),
                    selected.len()
                ),
                omitted_files: omitted,
                notes,
            };
        }
    }

    notes.push(format!(
        "所有返回文件均超出 {} 附件上限，已改为正文列出路径",
        format_bytes_human(max_total_bytes)
    ));
    DoneBundleResult {
        attachments: Vec::new(),
        attachments_line: "无".to_string(),
        omitted_files: omitted,
        notes,
    }
}

fn build_zip_bytes(files: &[ResolvedFile]) -> Result<Vec<u8>, String> {
    let cursor = Cursor::new(Vec::new());
    let mut writer = ZipWriter::new(cursor);
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .unix_permissions(0o644);

    for f in files {
        let data = fs::read(&f.canonical)
            .map_err(|e| format!("读取 {} 失败: {e}", f.display_path))?;
        writer
            .start_file(&f.zip_entry_name, options)
            .map_err(|e| format!("创建 zip 条目 {} 失败: {e}", f.zip_entry_name))?;
        writer
            .write_all(&data)
            .map_err(|e| format!("写入 zip 条目 {} 失败: {e}", f.zip_entry_name))?;
    }

    let finished = writer
        .finish()
        .map_err(|e| format!("完成 zip 打包失败: {e}"))?;
    Ok(finished.into_inner())
}

fn resolve_candidate_path(raw: &str, workdir: &Path) -> PathBuf {
    if let Some(abs) = context::parse_local_file_path(raw) {
        return abs;
    }
    let p = Path::new(raw);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        workdir.join(p)
    }
}

fn compute_display_and_zip_path(
    canonical: &Path,
    canonical_wd: Option<&Path>,
    file_name: &str,
) -> (String, String) {
    if let Some(wd) = canonical_wd {
        if let Ok(rel) = canonical.strip_prefix(wd) {
            let rel_slash = rel.to_string_lossy().replace('\\', "/");
            if !rel_slash.is_empty() {
                return (rel_slash.clone(), rel_slash);
            }
        }
    }
    let disp = canonical
        .to_string_lossy()
        .trim_start_matches(r"\\?\")
        .to_string();
    (disp, format!("external/{file_name}"))
}

fn make_unique_zip_name(base: &str, used: &mut HashSet<String>) -> String {
    let clean = base.trim_start_matches('/');
    let key = clean.to_ascii_lowercase();
    if used.insert(key) {
        return clean.to_string();
    }
    let p = Path::new(clean);
    let parent = p
        .parent()
        .map(|d| d.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();
    let stem = p
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let ext = p.extension().and_then(|e| e.to_str());
    for i in 2..1000 {
        let candidate_name = match ext {
            Some(e) => format!("{stem}_{i}.{e}"),
            None => format!("{stem}_{i}"),
        };
        let full = if parent.is_empty() {
            candidate_name
        } else {
            format!("{parent}/{candidate_name}")
        };
        if used.insert(full.to_ascii_lowercase()) {
            return full;
        }
    }
    clean.to_string()
}

/// Parse the priority-ordered file path list produced by GPT under `返回文件列表：` (or similar header).
pub fn parse_gpt_selected_files(gpt_output: &str) -> Vec<String> {
    let normalized = gpt_output.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.lines().collect();

    // Find the last occurrence of a `返回文件列表` / `返回文件` section header
    let header_idx = lines.iter().rposition(|line| {
        let t = line
            .trim()
            .trim_start_matches(['#', '*', '-', ' '])
            .trim_end_matches('*');
        t.starts_with("返回文件列表")
            || t.starts_with("返回文件：")
            || t.starts_with("返回文件:")
            || t.eq_ignore_ascii_case("return files:")
    });

    let Some(start) = header_idx else {
        return Vec::new();
    };

    let mut collected = Vec::new();
    // Inline items on the same line after `：` / `:`
    let header_line = lines[start].trim();
    if let Some((_, rest)) = header_line
        .split_once('：')
        .or_else(|| header_line.split_once(':'))
    {
        let r = rest.trim().trim_end_matches('*').trim();
        if !r.is_empty() && r != "无" {
            for p in parse_paths_from_line(r) {
                if !collected.contains(&p) {
                    collected.push(p);
                }
            }
        }
    }

    for line in lines.iter().skip(start + 1) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if !collected.is_empty() {
                break;
            }
            continue;
        }
        // Stop if another top-level heading/section begins
        if trimmed.starts_with("审查结论")
            || trimmed.starts_with("总结")
            || trimmed.starts_with("备注")
            || trimmed.starts_with("```")
        {
            if !collected.is_empty() {
                break;
            }
            continue;
        }
        let cleaned_line = strip_bullet_and_comment(trimmed);
        if cleaned_line.is_empty() || cleaned_line == "无" {
            continue;
        }
        for p in parse_paths_from_line(cleaned_line) {
            if !collected.contains(&p) {
                collected.push(p);
            }
        }
    }

    collected
}

fn strip_bullet_and_comment(line: &str) -> &str {
    let mut s = line.trim();
    for p in ["- ", "* ", "• ", "· "] {
        if let Some(rest) = s.strip_prefix(p) {
            s = rest.trim_start();
            break;
        }
    }
    let digits = s.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits > 0 {
        let rest = &s[digits..];
        for sep in [". ", "、", ") ", "）"] {
            if let Some(after) = rest.strip_prefix(sep) {
                s = after.trim_start();
                break;
            }
        }
    }
    // Strip trailing Chinese/ASCII explanatory notes like `src/lib.rs（核心实现）` or `src/lib.rs - 核心实现`
    if let Some((before, _)) = s.split_once("（") {
        s = before.trim();
    }
    if let Some((before, _)) = s.split_once(" - ") {
        s = before.trim();
    }
    if let Some((before, _)) = s.split_once(" — ") {
        s = before.trim();
    }
    if let Some((before, _)) = s.split_once(" #") {
        s = before.trim();
    }
    s.trim()
}

fn parse_paths_from_line(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    for seg in line.split(|c| matches!(c, '、' | '，' | ',' | ';' | '；')) {
        let t = seg
            .trim()
            .trim_matches(|c| matches!(c, '`' | '"' | '\'' | '<' | '>' | '[' | ']'));
        // Handle markdown link `[src/lib.rs](...)` -> take link text or target
        if let Some((label, _)) = t.split_once("](") {
            let clean_label = label.trim_matches(|c| matches!(c, '[' | '`' | ' '));
            if !clean_label.is_empty() {
                out.push(clean_label.to_string());
                continue;
            }
        }
        if !t.is_empty() && (t.contains('/') || t.contains('\\') || t.contains('.')) {
            out.push(t.to_string());
        }
    }
    out
}

/// Filter out dependency directories, build artifacts, and large/irrelevant binaries for `审查所需` mode.
pub fn filter_review_paths(paths: Vec<String>, workdir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    for raw in paths {
        let resolved = resolve_candidate_path(&raw, workdir);
        if is_excluded_review_path(&resolved) {
            continue;
        }
        if !out.contains(&raw) {
            out.push(raw);
        }
    }
    out
}

pub fn is_excluded_review_path(path: &Path) -> bool {
    for comp in path.components() {
        let name = comp.as_os_str().to_string_lossy().to_ascii_lowercase();
        if EXCLUDED_REVIEW_DIRS.contains(&name.as_str()) {
            return true;
        }
    }
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        if EXCLUDED_REVIEW_BINARY_EXTS.contains(&ext.to_ascii_lowercase().as_str()) {
            return true;
        }
    }
    false
}

/// List relevant non-build, non-dependency files inside `workdir` (up to `max_files`)
/// so a GPT file-selection step can pick review files when no GPT review step ran earlier.
pub fn list_workspace_files_for_review(workdir: &Path, max_files: usize) -> Vec<String> {
    let mut out = Vec::new();
    if !workdir.is_dir() {
        return out;
    }
    collect_workspace_files_rec(workdir, workdir, 0, 4, max_files, &mut out);
    out
}

fn collect_workspace_files_rec(
    root: &Path,
    dir: &Path,
    depth: usize,
    max_depth: usize,
    max_files: usize,
    out: &mut Vec<String>,
) {
    if depth >= max_depth || out.len() >= max_files {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        if out.len() >= max_files {
            break;
        }
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let name_lower = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if ft.is_dir() {
            if !EXCLUDED_REVIEW_DIRS.contains(&name_lower.as_str()) {
                collect_workspace_files_rec(root, &path, depth + 1, max_depth, max_files, out);
            }
        } else if ft.is_file() && !is_excluded_review_path(&path) {
            if let Ok(rel) = path.strip_prefix(root) {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
}

/// Deterministic fallback if `审查所需` is requested but GPT was unavailable/not allowed:
/// collect files created/edited during the task's process events (excluding dependencies & binaries).
pub fn fallback_modified_files_from_events(
    events: &[ProcessEvent],
    workdir: &Path,
) -> Vec<String> {
    let mut paths = Vec::new();
    for ev in events {
        if ev.kind != ProcessEventKind::FileOp {
            continue;
        }
        if !(ev.title.starts_with("Created file ") || ev.title.starts_with("Edited ")) {
            continue;
        }
        if let Some(ref detail) = ev.detail {
            for line in detail.lines() {
                let cleaned = line
                    .trim()
                    .trim_start_matches("[add]")
                    .trim_start_matches("[update]")
                    .trim();
                if cleaned.is_empty() {
                    continue;
                }
                let p = resolve_candidate_path(cleaned, workdir);
                if p.is_file() && !is_excluded_review_path(&p) {
                    let s = p.display().to_string();
                    if !paths.contains(&s) {
                        paths.push(s);
                    }
                }
            }
        }
    }
    paths
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use zip::ZipArchive;

    fn mk_temp_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("harness_done_bundle_{tag}_{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn two_small_files_attach_directly_without_zip() {
        let wd = mk_temp_dir("two");
        let zip_dir = wd.join("_zips");
        fs::create_dir_all(wd.join("src")).unwrap();
        fs::write(wd.join("src/lib.rs"), "pub fn hello() {}").unwrap();
        fs::write(wd.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();

        let res = prepare_done_attachments_with_limits(
            "T101",
            &[
                "src/lib.rs".to_string(),
                "Cargo.toml".to_string(),
                "missing.rs".to_string(),
            ],
            &wd,
            &zip_dir,
            5,
            5 * 1024 * 1024,
            20 * 1024 * 1024,
        );

        assert_eq!(res.attachments.len(), 2);
        assert!(!res.attachments[0].is_temp);
        assert_eq!(res.attachments[0].file_name, "lib.rs");
        assert_eq!(res.attachments[1].file_name, "Cargo.toml");
        assert!(res.attachments_line.contains("src/lib.rs"));
        assert!(res.attachments_line.contains("Cargo.toml"));
        assert!(res.omitted_files.is_empty());
        assert!(res.notes.iter().any(|n| n.contains("missing.rs")));

        let _ = fs::remove_dir_all(&wd);
    }

    #[test]
    fn eight_files_pack_into_zip_preserving_relative_paths() {
        let wd = mk_temp_dir("eight");
        let zip_dir = wd.join("_zips");
        fs::create_dir_all(wd.join("src/sub")).unwrap();
        fs::create_dir_all(wd.join("docs")).unwrap();

        let rels = [
            "src/a.rs",
            "src/b.rs",
            "src/c.rs",
            "src/sub/d.rs",
            "src/sub/e.rs",
            "docs/f.md",
            "docs/g.md",
            "Cargo.toml",
        ];
        for r in &rels {
            fs::write(wd.join(r), format!("content of {r}\n")).unwrap();
        }

        let raw: Vec<String> = rels.iter().map(|s| s.to_string()).collect();
        let res = prepare_done_attachments_with_limits(
            "T102",
            &raw,
            &wd,
            &zip_dir,
            5,
            5 * 1024 * 1024,
            20 * 1024 * 1024,
        );

        assert_eq!(res.attachments.len(), 1);
        assert_eq!(res.attachments[0].file_name, "review.zip");
        assert!(res.attachments[0].is_temp);
        assert!(res.attachments_line.starts_with("review.zip（"));
        assert!(res.omitted_files.is_empty());

        // Unzip and verify all 8 files exist with preserved relative paths
        let f = File::open(&res.attachments[0].file_path).unwrap();
        let mut archive = ZipArchive::new(f).unwrap();
        assert_eq!(archive.len(), 8);
        let mut names = Vec::new();
        for i in 0..archive.len() {
            let mut entry = archive.by_index(i).unwrap();
            let mut body = String::new();
            entry.read_to_string(&mut body).unwrap();
            assert!(body.contains(entry.name()));
            names.push(entry.name().to_string());
        }
        for r in &rels {
            assert!(names.contains(&r.to_string()), "missing {r} in zip");
        }

        let _ = fs::remove_dir_all(&wd);
    }

    #[test]
    fn oversized_bundle_keeps_priority_subset_and_lists_rest() {
        let wd = mk_temp_dir("cap");
        let zip_dir = wd.join("_zips");

        // Create 3 incompressible pseudo-random files (~4 KB each), set zip threshold=1 KB, cap=10 KB
        let make_noisy = |seed: u64, len: usize| -> Vec<u8> {
            let mut x = seed;
            let mut v = Vec::with_capacity(len);
            for _ in 0..len {
                x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                v.push((x >> 33) as u8);
            }
            v
        };
        fs::write(wd.join("p1.dat"), make_noisy(1, 4000)).unwrap();
        fs::write(wd.join("p2.dat"), make_noisy(2, 4000)).unwrap();
        fs::write(wd.join("p3.dat"), make_noisy(3, 4000)).unwrap();

        let res = prepare_done_attachments_with_limits(
            "T103",
            &[
                "p1.dat".to_string(),
                "p2.dat".to_string(),
                "p3.dat".to_string(),
            ],
            &wd,
            &zip_dir,
            5,
            1024,  // trigger zipping
            10_000, // cap allows p1 + p2 (~8.2 KB) but excludes p3 (~12.3 KB)
        );

        assert_eq!(res.attachments.len(), 1);
        assert!(res.attachments[0].size_bytes <= 10_000);
        assert_eq!(res.omitted_files, vec!["p3.dat".to_string()]);
        assert!(res.notes.iter().any(|n| n.contains("上限")));

        let f = File::open(&res.attachments[0].file_path).unwrap();
        let archive = ZipArchive::new(f).unwrap();
        assert_eq!(archive.len(), 2);

        let _ = fs::remove_dir_all(&wd);
    }

    #[test]
    fn parses_gpt_selected_files_and_filters_build_dirs() {
        let gpt_reply = r#"
代码整体逻辑清晰，测试通过。

审查结论：PASS

返回文件列表：
- `src/lib.rs`（核心入口）
- src/parser.rs - 新增解析逻辑
- target/release/harness.exe
- node_modules/pkg/index.js
- Cargo.toml
"#;
        let parsed = parse_gpt_selected_files(gpt_reply);
        assert_eq!(
            parsed,
            vec![
                "src/lib.rs",
                "src/parser.rs",
                "target/release/harness.exe",
                "node_modules/pkg/index.js",
                "Cargo.toml"
            ]
        );
        let filtered = filter_review_paths(parsed, Path::new("."));
        assert_eq!(filtered, vec!["src/lib.rs", "src/parser.rs", "Cargo.toml"]);
    }

    #[test]
    fn gmail_blocked_script_extensions_get_txt_suffix_in_zip() {
        let wd = mk_temp_dir("ps1_safe");
        let zip_dir = wd.join("_zips");
        fs::write(wd.join("run_scheduled.ps1"), "Write-Host 'hi'\n").unwrap();
        fs::write(wd.join("register_schedule.ps1"), "Register-ScheduledTask\n").unwrap();
        fs::write(wd.join("auto_apply.py"), "print('ok')\n").unwrap();

        let res = prepare_done_attachments_with_limits(
            "T035",
            &[
                "run_scheduled.ps1".to_string(),
                "register_schedule.ps1".to_string(),
                "auto_apply.py".to_string(),
            ],
            &wd,
            &zip_dir,
            2, // trigger zip
            5 * 1024 * 1024,
            20 * 1024 * 1024,
        );

        assert_eq!(res.attachments.len(), 1);
        assert!(res.notes.iter().any(|n| n.contains(".txt")));
        let f = File::open(&res.attachments[0].file_path).unwrap();
        let mut archive = ZipArchive::new(f).unwrap();
        let mut names = Vec::new();
        for i in 0..archive.len() {
            let entry = archive.by_index(i).unwrap();
            names.push(entry.name().to_string());
        }
        assert!(names.contains(&"run_scheduled.ps1.txt".to_string()));
        assert!(names.contains(&"register_schedule.ps1.txt".to_string()));
        assert!(names.contains(&"auto_apply.py".to_string()));
        assert!(!names.contains(&"run_scheduled.ps1".to_string()));

        let _ = fs::remove_dir_all(&wd);
    }
}
