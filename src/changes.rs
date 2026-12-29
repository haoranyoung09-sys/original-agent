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

type DirtyHashCache = Mutex<std::collections::HashMap<PathBuf, (std::time::SystemTime, u64, u64)>>;

static DIRTY_HASH_CACHE: OnceLock<DirtyHashCache> = OnceLock::new();

fn cached_file_digest(path: &PathBuf, meta: &fs::Metadata) -> Option<u64> {
    use std::hash::Hasher;
    use std::io::Read;

    let mtime = meta.modified().ok();
    let len = meta.len();
    if let Some(mt) = mtime {
        let cache = DIRTY_HASH_CACHE.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
        if let Ok(guard) = cache.lock() {
            if let Some(&(cached_mt, cached_len, digest)) = guard.get(path) {
                if cached_mt == mt && cached_len == len {
                    return Some(digest);
                }
            }
        }
    }

    let mut reader = std::fs::File::open(path).ok()?;
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    let mut buf = [0; 32768];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => hash.write(&buf[..n]),
            Err(_) => return None,
        }
    }
    let digest = hash.finish();
    if let Some(mt) = mtime {
        let cache = DIRTY_HASH_CACHE.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
        if let Ok(mut guard) = cache.lock() {
            if guard.len() > 4096 {
                guard.clear();
            }
            guard.insert(path.clone(), (mt, len, digest));
        }
    }
    Some(digest)
}

pub fn dirty_files(root: &std::path::Path) -> Option<DirtyFiles> {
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
            Ok(meta) if meta.is_file() => cached_file_digest(&path, &meta),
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

#[derive(Clone, Copy)]
enum DiffOp<'a> {
    Equal(&'a str),
    Remove(&'a str),
    Add(&'a str),
}

fn format_unified_hunks(old_lines: &[&str], new_lines: &[&str], context: usize) -> String {
    if old_lines == new_lines {
        return String::new();
    }
    // Bound LCS matrix size for huge files to stay fast and memory-safe.
    let ops: Vec<DiffOp<'_>> = if old_lines.len().saturating_mul(new_lines.len()) <= 4_000_000 {
        let m = old_lines.len();
        let n = new_lines.len();
        // Trim common prefix and suffix before allocating the DP table.
        let mut prefix = 0usize;
        while prefix < m && prefix < n && old_lines[prefix] == new_lines[prefix] {
            prefix += 1;
        }
        let mut suffix = 0usize;
        while suffix < (m - prefix)
            && suffix < (n - prefix)
            && old_lines[m - 1 - suffix] == new_lines[n - 1 - suffix]
        {
            suffix += 1;
        }
        let mid_old = &old_lines[prefix..m - suffix];
        let mid_new = &new_lines[prefix..n - suffix];
        let om = mid_old.len();
        let nn = mid_new.len();
        let mut result = Vec::with_capacity(m + n);
        for line in &old_lines[..prefix] {
            result.push(DiffOp::Equal(line));
        }
        if om.saturating_mul(nn) <= 1_000_000 {
            let cols = nn + 1;
            let mut dp = vec![0u32; (om + 1) * cols];
            for i in (0..om).rev() {
                for j in (0..nn).rev() {
                    dp[i * cols + j] = if mid_old[i] == mid_new[j] {
                        dp[(i + 1) * cols + j + 1] + 1
                    } else {
                        dp[(i + 1) * cols + j].max(dp[i * cols + j + 1])
                    };
                }
            }
            let (mut i, mut j) = (0usize, 0usize);
            while i < om && j < nn {
                if mid_old[i] == mid_new[j] {
                    result.push(DiffOp::Equal(mid_old[i]));
                    i += 1;
                    j += 1;
                } else if dp[(i + 1) * cols + j] >= dp[i * cols + j + 1] {
                    result.push(DiffOp::Remove(mid_old[i]));
                    i += 1;
                } else {
                    result.push(DiffOp::Add(mid_new[j]));
                    j += 1;
                }
            }
            while i < om {
                result.push(DiffOp::Remove(mid_old[i]));
                i += 1;
            }
            while j < nn {
                result.push(DiffOp::Add(mid_new[j]));
                j += 1;
            }
        } else {
            for line in mid_old {
                result.push(DiffOp::Remove(line));
            }
            for line in mid_new {
                result.push(DiffOp::Add(line));
            }
        }
        for line in &old_lines[m - suffix..] {
            result.push(DiffOp::Equal(line));
        }
        result
    } else {
        let mut fallback = Vec::with_capacity(old_lines.len() + new_lines.len());
        for line in old_lines {
            fallback.push(DiffOp::Remove(line));
        }
        for line in new_lines {
            fallback.push(DiffOp::Add(line));
        }
        fallback
    };

    let mut out = String::new();
    let changed: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter_map(|(idx, op)| (!matches!(op, DiffOp::Equal(_))).then_some(idx))
        .collect();
    if changed.is_empty() {
        return out;
    }

    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for idx in changed {
        let start = idx.saturating_sub(context);
        let end = (idx + context + 1).min(ops.len());
        if let Some(last) = ranges.last_mut() {
            if start <= last.1 {
                last.1 = last.1.max(end);
                continue;
            }
        }
        ranges.push((start, end));
    }

    for (start, end) in ranges {
        let old_before = ops[..start]
            .iter()
            .filter(|op| !matches!(op, DiffOp::Add(_)))
            .count();
        let new_before = ops[..start]
            .iter()
            .filter(|op| !matches!(op, DiffOp::Remove(_)))
            .count();
        let old_count = ops[start..end]
            .iter()
            .filter(|op| !matches!(op, DiffOp::Add(_)))
            .count();
        let new_count = ops[start..end]
            .iter()
            .filter(|op| !matches!(op, DiffOp::Remove(_)))
            .count();
        let old_start = if old_count == 0 {
            old_before
        } else {
            old_before + 1
        };
        let new_start = if new_count == 0 {
            new_before
        } else {
            new_before + 1
        };
        out.push_str(&format!(
            "@@ -{old_start},{old_count} +{new_start},{new_count} @@\n"
        ));
        for op in &ops[start..end] {
            match op {
                DiffOp::Equal(line) => out.push_str(&format!(" {line}\n")),
                DiffOp::Remove(line) => out.push_str(&format!("-{line}\n")),
                DiffOp::Add(line) => out.push_str(&format!("+{line}\n")),
            }
        }
    }
    out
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
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();
    out.push_str(&format!("--- {path_str}\n+++ {path_str}\n"));
    out.push_str(&format_unified_hunks(&old_lines, &new_lines, 3));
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

    #[test]
    fn unified_diff_emits_context_hunks_instead_of_full_file_dump() {
        let old: String = (1..=20).map(|i| format!("line {i}\n")).collect();
        let new = old.replace("line 10\n", "line TEN\n");
        let change = Change {
            path: PathBuf::from("demo.txt"),
            before: Some(old.into_bytes()),
            after: new.into_bytes(),
        };
        let rendered = format_change_diff(&change);
        assert!(rendered.contains("@@ -7,7 +7,7 @@"), "got:\n{rendered}");
        assert!(rendered.contains(" line 7\n"));
        assert!(rendered.contains("-line 10\n"));
        assert!(rendered.contains("+line TEN\n"));
        assert!(rendered.contains(" line 13\n"));
        assert!(
            !rendered.contains("line 1\n"),
            "unchanged distant lines should be omitted:\n{rendered}"
        );
        assert!(
            !rendered.contains("line 20\n"),
            "unchanged distant lines should be omitted:\n{rendered}"
        );
    }
}
