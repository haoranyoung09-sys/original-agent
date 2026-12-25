//! In-memory file-tool snapshots with conflict-aware undo.
use anyhow::{bail, Result};
use std::{
    fs,
    path::PathBuf,
    sync::{Mutex, OnceLock},
};
#[derive(Clone)]
struct Change {
    path: PathBuf,
    before: Option<Vec<u8>>,
    after: Vec<u8>,
}
const MAX_HISTORY_BYTES: usize = 64 * 1024 * 1024;

static HISTORY: OnceLock<Mutex<Vec<Vec<Change>>>> = OnceLock::new();
fn history() -> &'static Mutex<Vec<Vec<Change>>> {
    HISTORY.get_or_init(|| Mutex::new(Vec::new()))
}
fn lock_history() -> std::sync::MutexGuard<'static, Vec<Vec<Change>>> {
    history().lock().unwrap_or_else(|e| e.into_inner())
}
fn batch_bytes(batch: &[Change]) -> usize {
    batch
        .iter()
        .map(|c| c.before.as_ref().map_or(0, Vec::len) + c.after.len())
        .sum()
}
fn read(path: &PathBuf) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(v) => Ok(Some(v)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}
fn restore(c: &Change) -> Result<()> {
    match &c.before {
        Some(v) => fs::write(&c.path, v)?,
        None => {
            if c.path.exists() {
                fs::remove_file(&c.path)?;
            }
        }
    }
    Ok(())
}
pub fn apply(files: Vec<(PathBuf, Vec<u8>)>) -> Result<()> {
    let mut log = lock_history();
    let batch: Vec<Change> = files
        .into_iter()
        .map(|(path, after)| {
            Ok(Change {
                before: read(&path)?,
                path,
                after,
            })
        })
        .collect::<Result<_>>()?;
    for (i, c) in batch.iter().enumerate() {
        if let Err(error) = fs::write(&c.path, &c.after) {
            let mut failures = Vec::new();
            let mut failed_changes = Vec::new();
            for old in batch[..=i].iter().rev() {
                if let Err(e) = restore(old) {
                    failures.push(format!("{}: {e}", old.path.display()));
                    failed_changes.push(old.clone());
                }
            }
            if !failed_changes.is_empty() {
                log.push(failed_changes);
            }
            bail!(
                "Write failed: {error}; rollback errors: {}",
                failures.join("; ")
            );
        }
    }
    log.push(batch);
    // Evict oldest snapshot batches if total in-memory snapshots exceed budget.
    let mut total: usize = log.iter().map(|b| batch_bytes(b)).sum();
    while total > MAX_HISTORY_BYTES && log.len() > 1 {
        let removed = log.remove(0);
        total = total.saturating_sub(batch_bytes(&removed));
    }
    Ok(())
}
pub fn undo(all: bool) -> Result<String> {
    let mut log = lock_history();
    if log.is_empty() {
        return Ok("Nothing to undo".into());
    }
    let start = if all { 0 } else { log.len().saturating_sub(1) };
    let mut latest = std::collections::BTreeMap::new();
    for batch in &log[start..] {
        for c in batch {
            latest.insert(c.path.clone(), c.after.clone());
        }
    }
    for (path, expected) in latest {
        if read(&path)? != Some(expected) {
            bail!(
                "Undo conflict: {} changed outside file tools",
                path.display()
            );
        }
    }
    while log.len() > start {
        for c in log.last().unwrap().iter().rev() {
            restore(c)?;
        }
        log.pop();
    }
    Ok("Undo complete (file-tool changes only)".into())
}
/// Fingerprint dirty files only, including files already dirty before this turn.
pub type DirtyFiles = std::collections::BTreeMap<PathBuf, Option<u64>>;
pub fn dirty_files(root: &std::path::Path) -> Option<DirtyFiles> {
    use std::hash::Hasher;
    use std::io::Read;
    let clean_root = crate::security::strip_verbatim_prefix(root);
    let mut cmd = std::process::Command::new("git");
    crate::security::scrub_subprocess_env(&mut cmd);
    let output = cmd
        .current_dir(&clean_root)
        .args([
            "ls-files",
            "--modified",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
            ".",
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let mut files = DirtyFiles::new();
    for raw in output.stdout.split(|c| *c == 0).filter(|s| !s.is_empty()) {
        let Ok(rel) = std::str::from_utf8(raw) else {
            continue;
        };
        let path = root.join(rel);
        let digest = match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() => {
                let Ok(mut reader) = std::fs::File::open(&path) else {
                    files.insert(path, None);
                    continue;
                };
                let mut hash = std::collections::hash_map::DefaultHasher::new();
                let mut buf = [0; 32768];
                let mut ok = true;
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => hash.write(&buf[..n]),
                        Err(_) => {
                            ok = false;
                            break;
                        }
                    }
                }
                if ok {
                    Some(hash.finish())
                } else {
                    None
                }
            }
            _ => None,
        };
        files.insert(path, digest);
    }
    Some(files)
}
pub fn changed_paths(
    before: &Option<DirtyFiles>,
    after: &Option<DirtyFiles>,
) -> std::collections::BTreeSet<PathBuf> {
    match (before, after) {
        (Some(a), Some(b)) => a
            .keys()
            .chain(b.keys())
            .filter(|p| a.get(*p) != b.get(*p))
            .cloned()
            .collect(),
        _ => Default::default(),
    }
}

pub fn paths_since(revision: usize) -> std::collections::BTreeSet<PathBuf> {
    lock_history()
        .iter()
        .skip(revision)
        .flatten()
        .map(|change| change.path.clone())
        .collect()
}

fn format_change_diff(c: &Change) -> String {
    let mut out = String::new();
    let path_str = crate::security::sanitize_terminal_text(&c.path.display().to_string());
    let before_bytes = c.before.as_deref().unwrap_or_default();
    if crate::security::is_binary_bytes(before_bytes) || crate::security::is_binary_bytes(&c.after)
    {
        out.push_str(&format!(
            "--- {path_str}\n+++ {path_str}\n[Binary file changed: {} -> {} bytes]\n",
            before_bytes.len(),
            c.after.len()
        ));
        return out;
    }
    let old = crate::security::sanitize_terminal_text(&String::from_utf8_lossy(before_bytes));
    let new = crate::security::sanitize_terminal_text(&String::from_utf8_lossy(&c.after));
    out.push_str(&format!(
        "--- {path_str}\n+++ {path_str}\n@@ -1,{} +1,{} @@\n",
        old.lines().count(),
        new.lines().count()
    ));
    for line in old.lines() {
        out.push_str(&format!("-{line}\n"));
    }
    for line in new.lines() {
        out.push_str(&format!("+{line}\n"));
    }
    out
}

pub fn diff() -> String {
    let log = lock_history();
    let mut out = String::new();
    for batch in log.iter() {
        for c in batch {
            out.push_str(&format_change_diff(c));
        }
    }
    if out.is_empty() {
        "No recorded changes".into()
    } else {
        out
    }
}

pub fn diff_styled() -> String {
    use std::io::IsTerminal;
    let raw = diff();
    if !crate::ui::color_enabled()
        || !std::io::stdout().is_terminal()
        || raw == "No recorded changes"
    {
        return raw;
    }
    raw.lines()
        .map(|line| {
            if line.starts_with("+++") || line.starts_with("---") {
                format!("\x1b[1m{line}\x1b[0m")
            } else if line.starts_with("@@") {
                format!("\x1b[36m{line}\x1b[0m")
            } else if line.starts_with('+') {
                format!("\x1b[32m{line}\x1b[0m")
            } else if line.starts_with('-') {
                format!("\x1b[31m{line}\x1b[0m")
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn revision() -> usize {
    lock_history().len()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn snapshots_restore_bytes_and_remove_new_files() {
        let path = std::env::temp_dir().join(format!("original-restore-{}", std::process::id()));
        let c = Change {
            path: path.clone(),
            before: Some(b"original\r\n".to_vec()),
            after: b"new".to_vec(),
        };
        fs::write(&path, &c.after).unwrap();
        restore(&c).unwrap();
        assert_eq!(read(&path).unwrap(), c.before);
        restore(&Change { before: None, ..c }).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn diff_renders_binary_summary_and_sanitizes_terminal_escapes() {
        let bin = Change {
            path: PathBuf::from("doc.docx"),
            before: None,
            after: b"PK\x03\x04\x00\x00binary".to_vec(),
        };
        let rendered = format_change_diff(&bin);
        assert!(
            rendered.contains("binary") || rendered.contains("Binary"),
            "expected binary summary: {rendered}"
        );

        let evil = Change {
            path: PathBuf::from("a.txt"),
            before: Some(b"old\n".to_vec()),
            after: b"new\x1b]7700;shell=1\x07\n".to_vec(),
        };
        let rendered_evil = format_change_diff(&evil);
        assert!(
            !rendered_evil.contains("\x1b]7700"),
            "diff must sanitize OSC escape sequences: {rendered_evil:?}"
        );
    }
}
