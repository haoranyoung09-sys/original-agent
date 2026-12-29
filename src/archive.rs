//! Local append-only conversation archives. No credential files are archived.
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::{SystemTime, UNIX_EPOCH},
};

const TOPIC_WIDTH: usize = 24;
const MAX_RETAINED_SESSIONS: usize = 200;

struct Archive {
    dir: PathBuf,
    id: String,
    cwd: PathBuf,
    model: String,
    started_unix: u64,
    materialized: bool,
    secrets: Vec<String>,
    topic: Option<String>,
}

static ACTIVE: OnceLock<Mutex<Option<Archive>>> = OnceLock::new();

fn active() -> &'static Mutex<Option<Archive>> {
    ACTIVE.get_or_init(|| Mutex::new(None))
}

fn lock_active() -> std::sync::MutexGuard<'static, Option<Archive>> {
    active().lock().unwrap_or_else(|e| e.into_inner())
}

fn base() -> Result<PathBuf> {
    Ok(crate::config::Config::config_dir()?.join("sessions"))
}

fn private_write(path: &Path, text: &str, append: bool) -> Result<()> {
    let mut options = OpenOptions::new();
    options
        .write(true)
        .create(true)
        .append(append)
        .truncate(!append);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(text.as_bytes())?;
    file.flush()?;
    drop(file);
    let _ = crate::security::restrict_path_owner_only(path, false);
    Ok(())
}

fn redact(text: &str, secrets: &[String]) -> String {
    crate::security::redact_secrets(text, secrets)
}

fn cell_width(c: char) -> usize {
    unicode_width::UnicodeWidthChar::width(c).unwrap_or(0)
}

fn compact_topic(text: &str) -> String {
    let mut collapsed = String::new();
    let mut gap = false;
    for c in text.chars() {
        if c.is_control() || c.is_whitespace() {
            if !collapsed.is_empty() {
                gap = true;
            }
            continue;
        }
        if gap {
            collapsed.push(' ');
            gap = false;
        }
        collapsed.push(c);
    }

    let cutoff = collapsed.find(['。', '！', '？', '.', '!', '?']);
    let source = if let Some(end) = cutoff {
        let sentence = collapsed[..end].trim();
        if substantial(sentence) {
            sentence
        } else {
            collapsed.as_str()
        }
    } else {
        collapsed.as_str()
    };

    let chars: Vec<char> = source.chars().filter(|c| !c.is_control()).collect();
    let mut out = String::new();
    let mut used = 0;
    for (i, c) in chars.iter().copied().enumerate() {
        let w = cell_width(c);
        let last = i + 1 == chars.len();
        if used + w > TOPIC_WIDTH {
            while used + 1 > TOPIC_WIDTH && !out.is_empty() {
                if let Some(popped) = out.pop() {
                    used -= cell_width(popped);
                }
            }
            if used < TOPIC_WIDTH {
                out.push('…');
            }
            break;
        }
        out.push(c);
        used += w;
        if last {
            break;
        }
    }
    out
}

fn substantial(text: &str) -> bool {
    text.chars()
        .filter(|c| c.is_alphanumeric() || !c.is_ascii())
        .count()
        >= 2
}

fn topic_from_user_payload(data: &Value) -> Option<String> {
    let text = data.as_str()?;
    let topic = compact_topic(text);
    substantial(&topic).then_some(topic)
}

fn event_payload(raw: &str) -> Value {
    serde_json::from_str(raw).unwrap_or_else(|_| json!(raw))
}

fn upsert_topic(dir: &Path, topic: &str) -> Result<()> {
    let path = dir.join("metadata.json");
    let mut value = fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .unwrap_or_else(|| json!({}));
    if let Some(object) = value.as_object_mut() {
        object.insert("topic".into(), json!(topic));
    }
    private_write(&path, &value.to_string(), false)
}

fn maybe_set_topic(archive: &mut Archive, data: &Value) {
    if archive
        .topic
        .as_ref()
        .is_some_and(|topic| !topic.is_empty())
    {
        return;
    }
    let Some(topic) = topic_from_user_payload(data) else {
        return;
    };
    let topic = redact(&topic, &archive.secrets);
    if topic.trim().is_empty() {
        return;
    }
    if upsert_topic(&archive.dir, &topic).is_ok() {
        archive.topic = Some(topic);
    }
}

fn topic_from_events(dir: &Path) -> Option<String> {
    let path = dir.join("events.jsonl");
    let text = fs::read_to_string(path).ok()?;
    for line in text.lines() {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if value["kind"].as_str() != Some("user") {
            continue;
        }
        if let Some(raw) = value["text"].as_str() {
            if let Some(topic) = topic_from_user_payload(&event_payload(raw)) {
                return Some(topic);
            }
        }
    }
    None
}

fn session_topic(metadata: &Value, dir: &Path) -> String {
    metadata["topic"]
        .as_str()
        .map(str::trim)
        .filter(|topic| !topic.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| topic_from_events(dir))
        .filter(|topic| !topic.is_empty())
        .unwrap_or_else(|| "未命名会话".into())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionEntry {
    pub id: String,
    pub topic: String,
    pub model: String,
}

fn normalize_cwd(raw: &str) -> String {
    let trimmed = raw.strip_prefix(r"\\?\").unwrap_or(raw);
    #[cfg(windows)]
    {
        trimmed.replace('/', "\\").to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        trimmed.to_string()
    }
}

fn id_sort_key(id: &str) -> (u128, &str) {
    let ts = id
        .split('-')
        .next()
        .and_then(|s| s.parse::<u128>().ok())
        .unwrap_or(0);
    (ts, id)
}

pub fn list_entries(cwd: &Path) -> Result<Vec<SessionEntry>> {
    let root = base()?;
    if !root.exists() {
        return Ok(Vec::new());
    }
    let target_cwd = normalize_cwd(&cwd.to_string_lossy());
    let mut rows = Vec::new();
    for entry in fs::read_dir(root)? {
        let dir = entry?.path();
        let Ok(raw) = fs::read_to_string(dir.join("metadata.json")) else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let Some(entry_cwd) = value["cwd"].as_str() else {
            continue;
        };
        if normalize_cwd(entry_cwd) != target_cwd {
            continue;
        }
        let id = value["id"].as_str().unwrap_or("?").to_string();
        let topic = session_topic(&value, &dir);
        let model = value["model"].as_str().unwrap_or("?").to_string();
        rows.push(SessionEntry { id, topic, model });
    }
    rows.sort_by(|a, b| id_sort_key(&b.id).cmp(&id_sort_key(&a.id)));
    Ok(rows)
}

fn list_sessions(cwd: &Path, compact: bool) -> Result<String> {
    let root = base()?;
    if !root.exists() {
        return Ok("No sessions".into());
    }
    let entries = list_entries(cwd)?;
    if entries.is_empty() {
        return Ok("当前项目暂无会话记录".into());
    }
    Ok(entries
        .into_iter()
        .map(|e| {
            if compact {
                e.topic
            } else {
                format!("{}  ·  {}\n  {}", e.topic, e.model, e.id)
            }
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

fn extract_text_from_message(msg: &Value) -> Option<(String, String)> {
    let role = msg.get("role")?.as_str()?;
    if role != "user" && role != "assistant" {
        return None;
    }
    let content = msg.get("content")?;
    let text = if let Some(s) = content.as_str() {
        s.trim().to_string()
    } else {
        let arr = content.as_array()?;
        arr.iter()
            .filter_map(|block| {
                if block.get("type").and_then(Value::as_str) == Some("text") {
                    block.get("text").and_then(Value::as_str)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
            .trim()
            .to_string()
    };
    if text.is_empty() {
        return None;
    }
    Some((role.to_string(), text))
}

fn load_turns_from_dir(dir: &Path) -> Result<(String, Vec<(String, String)>)> {
    let topic = fs::read_to_string(dir.join("metadata.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .map(|value| session_topic(&value, dir))
        .unwrap_or_else(|| "未命名会话".into());
    let path = dir.join("events.jsonl");
    if !path.exists() {
        return Ok((topic, Vec::new()));
    }
    let mut messages: Vec<(String, String)> = Vec::new();
    for line in fs::read_to_string(&path)?.lines() {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if value["kind"].as_str() != Some("turn") {
            continue;
        }
        let Some(raw) = value["text"].as_str() else {
            continue;
        };
        let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(raw) else {
            continue;
        };
        for item in &arr {
            if let Some((role, text)) = extract_text_from_message(item) {
                if let Some(last) = messages.last_mut() {
                    if last.0 == role {
                        if last.1 != text {
                            last.1.push_str("\n\n");
                            last.1.push_str(&text);
                        }
                        continue;
                    }
                }
                messages.push((role, text));
            }
        }
    }
    Ok((topic, messages))
}

pub struct RestoredConversation {
    pub id: String,
    pub topic: String,
    pub messages: Vec<(String, String)>,
}

/// Restore user/assistant text turns from a saved archive for `/resume [id]`.
/// When `id` is `None`, picks the most recent archive in `cwd` that has saved turns
/// (skipping the current empty session).
pub fn load_conversation(cwd: &Path, id: Option<&str>) -> Result<RestoredConversation> {
    if let Some(id) = id {
        let dir = checked_id(id.trim())?;
        let (topic, messages) = load_turns_from_dir(&dir)?;
        if messages.is_empty() {
            bail!("归档 {id} 中没有可恢复的对话记录");
        }
        return Ok(RestoredConversation {
            id: id.trim().to_string(),
            topic,
            messages,
        });
    }
    let active_dir = lock_active().as_ref().map(|a| a.dir.clone());
    let entries = list_entries(cwd)?;
    for entry in entries {
        let Ok(dir) = checked_id(&entry.id) else {
            continue;
        };
        if active_dir.as_deref() == Some(dir.as_path()) {
            continue;
        }
        let Ok((topic, messages)) = load_turns_from_dir(&dir) else {
            continue;
        };
        if !messages.is_empty() {
            return Ok(RestoredConversation {
                id: entry.id,
                topic,
                messages,
            });
        }
    }
    bail!("当前项目没有可恢复的历史会话")
}

pub fn is_recording() -> bool {
    lock_active().is_some()
}

pub fn register_secret(secret: &str) {
    let trimmed = secret.trim();
    if trimmed.is_empty() {
        return;
    }
    let mut guard = lock_active();
    if let Some(archive) = guard.as_mut() {
        if !archive.secrets.iter().any(|s| s == trimmed) {
            archive.secrets.push(trimmed.to_string());
        }
    }
}

fn ensure_materialized(archive: &mut Archive) -> Result<()> {
    if archive.materialized {
        return Ok(());
    }
    if let Some(sessions_root) = archive.dir.parent() {
        crate::security::ensure_private_dir(sessions_root)?;
    }
    crate::security::ensure_private_dir(&archive.dir)?;
    let mut meta = json!({
        "id": archive.id,
        "cwd": archive.cwd,
        "model": archive.model,
        "started_unix": archive.started_unix,
    });
    if let Some(topic) = &archive.topic {
        meta["topic"] = json!(topic);
    }
    private_write(&archive.dir.join("metadata.json"), &meta.to_string(), false)?;
    archive.materialized = true;
    Ok(())
}

fn prune_stale_archives_in(sessions_root: &Path, max_keep: usize) {
    let Ok(rd) = fs::read_dir(sessions_root) else {
        return;
    };
    let mut valid_dirs: Vec<(String, PathBuf)> = Vec::new();
    for entry in rd.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        if !dir.join("events.jsonl").exists() {
            let _ = fs::remove_dir_all(&dir);
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        valid_dirs.push((name, dir));
    }
    if valid_dirs.len() > max_keep {
        valid_dirs.sort_by(|a, b| id_sort_key(&b.0).cmp(&id_sort_key(&a.0)));
        for (_, old_dir) in valid_dirs.into_iter().skip(max_keep) {
            let _ = fs::remove_dir_all(old_dir);
        }
    }
}

pub fn start(root: &Path, model: &str, disabled: bool) -> Result<()> {
    if disabled {
        return Ok(());
    }
    let sessions_root = base()?;
    if sessions_root.exists() {
        prune_stale_archives_in(&sessions_root, MAX_RETAINED_SESSIONS);
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?;
    let id = format!("{}-{}", now.as_nanos(), std::process::id());
    let dir = sessions_root.join(&id);
    let mut secrets = crate::security::all_env_api_keys();
    if let Ok(cfg) = crate::config::Config::load() {
        if let Some(key) = cfg.api_key {
            if !key.trim().is_empty() {
                secrets.push(key);
            }
        }
    }
    secrets.sort();
    secrets.dedup();
    *lock_active() = Some(Archive {
        dir,
        id,
        cwd: root.to_path_buf(),
        model: model.to_string(),
        started_unix: now.as_secs(),
        materialized: false,
        secrets,
        topic: None,
    });
    Ok(())
}

pub fn record(kind: &str, data: Value) {
    let mut guard = lock_active();
    let Some(archive) = guard.as_mut() else {
        return;
    };
    if let Err(e) = ensure_materialized(archive) {
        eprintln!("Archive init failed: {e}");
        return;
    }
    let mut all_secrets = archive.secrets.clone();
    all_secrets.extend(crate::security::all_env_api_keys());
    all_secrets.sort();
    all_secrets.dedup();
    if kind == "user" {
        archive.secrets = all_secrets.clone();
        maybe_set_topic(archive, &data);
    }
    let payload = redact(&data.to_string(), &all_secrets);
    let event = json!({
        "kind": kind,
        "time_unix": SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        "text": payload
    });
    if let Err(e) = private_write(
        &archive.dir.join("events.jsonl"),
        &(event.to_string() + "\n"),
        true,
    ) {
        eprintln!("Archive write failed: {e}");
    }
}

fn checked_id_in(root: &Path, id: &str) -> Result<PathBuf> {
    if id.is_empty() || !id.bytes().all(|c| c.is_ascii_digit() || c == b'-') {
        bail!("Invalid session ID");
    }
    let root_canon = root.canonicalize()?;
    let dir = root_canon.join(id).canonicalize()?;
    if !dir.starts_with(&root_canon) || dir == root_canon {
        bail!("Session path escapes archive directory");
    }
    Ok(dir)
}

fn checked_id(id: &str) -> Result<PathBuf> {
    checked_id_in(&base()?, id)
}

fn delete_session_in(root: &Path, id: &str) -> Result<()> {
    let dir = checked_id_in(root, id.trim())?;
    fs::remove_dir_all(&dir)?;
    let mut guard = lock_active();
    if guard
        .as_ref()
        .is_some_and(|a| fs::canonicalize(&a.dir).ok().as_deref() == Some(dir.as_path()))
    {
        *guard = None;
    }
    Ok(())
}

fn clear_all_sessions_in(root: &Path) -> Result<usize> {
    if !root.exists() {
        return Ok(0);
    }
    let mut removed = 0usize;
    for entry in fs::read_dir(root)? {
        let dir = entry?.path();
        if dir.is_dir() && fs::remove_dir_all(&dir).is_ok() {
            removed += 1;
        }
    }
    *lock_active() = None;
    Ok(removed)
}

pub fn purge_all_in(config_dir: &Path) -> Result<usize> {
    let sessions_removed = clear_all_sessions_in(&config_dir.join("sessions"))?;
    let _ = fs::remove_file(config_dir.join("history"));
    let _ = fs::remove_file(config_dir.join("llama-server.log"));
    Ok(sessions_removed)
}

pub fn purge_all() -> Result<usize> {
    purge_all_in(&crate::config::Config::config_dir()?)
}

fn clear_project_sessions_in(root: &Path, cwd: &Path) -> Result<usize> {
    if !root.exists() {
        return Ok(0);
    }
    let target_cwd = normalize_cwd(&cwd.to_string_lossy());
    let mut removed = 0usize;
    let mut removed_dirs = Vec::new();
    for entry in fs::read_dir(root)? {
        let dir = entry?.path();
        if !dir.is_dir() {
            continue;
        }
        let Ok(raw) = fs::read_to_string(dir.join("metadata.json")) else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let Some(entry_cwd) = value["cwd"].as_str() else {
            continue;
        };
        if normalize_cwd(entry_cwd) != target_cwd {
            continue;
        }
        let canon = fs::canonicalize(&dir).ok();
        if fs::remove_dir_all(&dir).is_ok() {
            removed += 1;
            if let Some(c) = canon {
                removed_dirs.push(c);
            }
        }
    }
    let mut guard = lock_active();
    if let Some(active_dir) = guard.as_ref().map(|a| a.dir.clone()) {
        if !active_dir.exists()
            || fs::canonicalize(&active_dir)
                .ok()
                .is_some_and(|c| removed_dirs.contains(&c))
        {
            *guard = None;
        }
    }
    Ok(removed)
}

fn markdown(dir: &Path) -> Result<String> {
    let topic = fs::read_to_string(dir.join("metadata.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .map(|value| session_topic(&value, dir))
        .unwrap_or_else(|| "original session".into());
    let mut out = format!("# {topic}\n\n");
    let path = dir.join("events.jsonl");
    if !path.exists() {
        return Ok(out);
    }
    for line in fs::read_to_string(path)?.lines() {
        match serde_json::from_str::<Value>(line) {
            Ok(value) => {
                out.push_str(&format!(
                    "## {}\n\n",
                    value["kind"].as_str().unwrap_or("event")
                ));
                for line in value["text"].as_str().unwrap_or("").lines() {
                    out.push_str(&format!("> {line}\n"));
                }
                out.push('\n');
            }
            Err(_) => out.push_str("[Unreadable or incomplete event]\n"),
        }
    }
    Ok(out)
}

fn command_with_root(
    line: &str,
    cwd: &Path,
    sessions_root: Option<&Path>,
) -> Option<Result<String>> {
    if line == "/sessions" {
        return Some(list_sessions(cwd, true));
    }
    if line == "/history" {
        return Some(list_sessions(cwd, false));
    }
    if line == "/history clear" {
        return Some((|| {
            let root = match sessions_root {
                Some(r) => r.to_path_buf(),
                None => base()?,
            };
            let removed = clear_project_sessions_in(&root, cwd)?;
            Ok(format!("已清除当前项目的 {removed} 条本地会话归档。"))
        })());
    }
    if line == "/history clear all" {
        return Some((|| {
            let root = match sessions_root {
                Some(r) => r.to_path_buf(),
                None => base()?,
            };
            let removed = clear_all_sessions_in(&root)?;
            Ok(format!("已清除全部项目的 {removed} 条本地会话归档。"))
        })());
    }
    if let Some(id) = line.strip_prefix("/history delete ") {
        let id = id.trim();
        return Some((|| {
            let root = match sessions_root {
                Some(r) => r.to_path_buf(),
                None => base()?,
            };
            delete_session_in(&root, id)?;
            Ok(format!("已删除归档 {id}。"))
        })());
    }
    if let Some(id) = line
        .strip_prefix("/session show ")
        .or_else(|| line.strip_prefix("/history "))
    {
        return Some((|| {
            let dir = match sessions_root {
                Some(r) => checked_id_in(r, id.trim())?,
                None => checked_id(id.trim())?,
            };
            markdown(&dir)
        })());
    }
    if line == "/export" {
        return Some((|| {
            let mut guard = lock_active();
            let archive = guard
                .as_mut()
                .ok_or_else(|| anyhow::anyhow!("Recording is disabled"))?;
            ensure_materialized(archive)?;
            let path = archive.dir.join("summary.md");
            private_write(&path, &markdown(&archive.dir)?, false)?;
            Ok(path.display().to_string())
        })());
    }
    None
}

pub fn command(line: &str, cwd: &Path) -> Option<Result<String>> {
    command_with_root(line, cwd, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "original-archive-{name}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn writes_events_and_exports_partial_log() {
        let dir = temp_dir("partial");
        let path = dir.join("events.jsonl");
        private_write(&path, "{\"kind\":\"user\",\"text\":\"hello\"}\n", false).unwrap();
        private_write(&path, "{incomplete", true).unwrap();
        let text = markdown(&dir).unwrap();
        assert!(text.contains("hello"));
        assert!(text.contains("incomplete event"));
        fs::remove_file(path).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn rejects_traversal() {
        assert!(checked_id("../secret").is_err());
    }

    #[test]
    fn removes_known_keys_and_auth_lines() {
        let out = redact("key abc\nAuthorization: Bearer x", &["abc".into()]);
        assert!(!out.contains("abc"), "{out}");
        assert!(!out.contains("Bearer x"), "{out}");
        assert_eq!(out, "key [REDACTED]\nAuthorization: Bearer [REDACTED]");
    }

    #[test]
    fn compact_topic_keeps_first_sentence_and_truncates() {
        assert_eq!(
            compact_topic("  修复  侧栏颜色。随后再改文档。"),
            "修复 侧栏颜色"
        );
        assert_eq!(compact_topic("ok"), "ok");
        let long = "我想让history自动总结当前会话的主题并显示在侧栏和列表里";
        let topic = compact_topic(long);
        assert!(topic.ends_with('…'), "{topic}");
        assert!(topic.starts_with("我想让history"), "{topic}");
        assert!(topic.chars().map(cell_width).sum::<usize>() <= TOPIC_WIDTH);
    }

    #[test]
    fn session_topic_prefers_metadata_then_first_user_event() {
        let dir = temp_dir("topic");
        private_write(
            &dir.join("events.jsonl"),
            "{\"kind\":\"user\",\"text\":\"\\\"为 history 自动总结主题\\\"\"}\n",
            false,
        )
        .unwrap();
        private_write(
            &dir.join("metadata.json"),
            "{\"id\":\"1\",\"model\":\"m\"}",
            false,
        )
        .unwrap();
        let metadata = json!({"id":"1","model":"m"});
        assert_eq!(session_topic(&metadata, &dir), "为 history 自动总结主题");
        let named = json!({"id":"1","model":"m","topic":"固定主题"});
        assert_eq!(session_topic(&named, &dir), "固定主题");
        fs::remove_file(dir.join("events.jsonl")).unwrap();
        fs::remove_file(dir.join("metadata.json")).unwrap();
        let empty = temp_dir("empty-topic");
        assert_eq!(session_topic(&json!({}), &empty), "未命名会话");
        fs::remove_dir(empty).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn first_user_payload_sets_topic_once_and_redacts_secrets() {
        let dir = temp_dir("set-topic");
        private_write(
            &dir.join("metadata.json"),
            "{\"id\":\"1\",\"cwd\":\".\"}",
            false,
        )
        .unwrap();
        let mut archive = Archive {
            dir: dir.clone(),
            id: "1".into(),
            cwd: PathBuf::from("."),
            model: "m".into(),
            started_unix: 1,
            materialized: true,
            secrets: vec!["sk-secret".into()],
            topic: None,
        };
        maybe_set_topic(&mut archive, &json!("用 sk-secret 改文档"));
        assert_eq!(archive.topic.as_deref(), Some("用 [REDACTED] 改文档"));
        maybe_set_topic(&mut archive, &json!("第二条消息不应覆盖主题"));
        assert_eq!(archive.topic.as_deref(), Some("用 [REDACTED] 改文档"));
        let saved: Value =
            serde_json::from_str(&fs::read_to_string(dir.join("metadata.json")).unwrap()).unwrap();
        assert_eq!(saved["topic"].as_str(), Some("用 [REDACTED] 改文档"));
        fs::remove_file(dir.join("metadata.json")).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn loads_anthropic_and_openai_turns_for_resume() {
        let dir = temp_dir("resume");
        private_write(
            &dir.join("metadata.json"),
            "{\"id\":\"1\",\"topic\":\"恢复测试\"}",
            false,
        )
        .unwrap();
        let turn_payload = json!([
            {"role": "user", "content": "你好"},
            {"role": "assistant", "content": [{"type": "thinking", "thinking": "hmm"}, {"type": "text", "text": "你好！"}]},
            {"role": "tool", "content": "ignored tool output"},
            {"role": "user", "content": "继续"},
            {"role": "assistant", "content": "好的"}
        ]);
        let ev = json!({"kind": "turn", "time_unix": 1, "text": turn_payload.to_string()});
        private_write(&dir.join("events.jsonl"), &(ev.to_string() + "\n"), false).unwrap();
        let (topic, msgs) = load_turns_from_dir(&dir).unwrap();
        assert_eq!(topic, "恢复测试");
        assert_eq!(
            msgs,
            vec![
                ("user".into(), "你好".into()),
                ("assistant".into(), "你好！".into()),
                ("user".into(), "继续".into()),
                ("assistant".into(), "好的".into()),
            ]
        );
        fs::remove_file(dir.join("events.jsonl")).unwrap();
        fs::remove_file(dir.join("metadata.json")).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn redact_preserves_single_line_json_turn_for_resume() {
        let turn = json!([
            {"role": "user", "content": "Explain Authorization: Bearer topsecret999"},
            {"role": "assistant", "content": "Never expose Bearer tokens."}
        ]);
        let redacted = redact(&turn.to_string(), &[]);
        assert!(
            !redacted.contains("topsecret999"),
            "secret must be redacted: {redacted}"
        );
        let parsed: Value = serde_json::from_str(&redacted)
            .expect("redacted turn must remain valid JSON for /resume");
        assert_eq!(parsed.as_array().unwrap().len(), 2);
    }

    #[test]
    fn delete_and_clear_sessions_manage_user_privacy() {
        let root = temp_dir("privacy-ops");
        let s1 = root.join("100-1");
        let s2 = root.join("200-1");
        fs::create_dir_all(&s1).unwrap();
        fs::create_dir_all(&s2).unwrap();
        let proj_a = Path::new("/proj/a");
        let proj_b = Path::new("/proj/b");
        private_write(
            &s1.join("metadata.json"),
            &json!({"id":"100-1","cwd":proj_a,"model":"m"}).to_string(),
            false,
        )
        .unwrap();
        private_write(
            &s2.join("metadata.json"),
            &json!({"id":"200-1","cwd":proj_b,"model":"m"}).to_string(),
            false,
        )
        .unwrap();

        let removed = clear_project_sessions_in(&root, proj_a).unwrap();
        assert_eq!(removed, 1);
        assert!(!s1.exists());
        assert!(s2.exists());

        delete_session_in(&root, "200-1").unwrap();
        assert!(!s2.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn history_clear_all_command_is_recognized() {
        let cfg_dir = temp_dir("purge-all");
        let sessions = cfg_dir.join("sessions");
        fs::create_dir_all(sessions.join("100-1")).unwrap();
        fs::create_dir_all(sessions.join("200-1")).unwrap();
        fs::write(cfg_dir.join("history"), "secret cmd\n").unwrap();
        fs::write(cfg_dir.join("llama-server.log"), "server log\n").unwrap();

        let res = command_with_root("/history clear all", Path::new("."), Some(&sessions))
            .expect("recognized")
            .expect("clear all succeeded");
        assert!(res.contains("2"));
        assert!(!sessions.join("100-1").exists());
        assert!(!sessions.join("200-1").exists());

        // Also test full purge_all_in wiping history and llama-server.log
        fs::create_dir_all(sessions.join("300-1")).unwrap();
        let purged = purge_all_in(&cfg_dir).unwrap();
        assert_eq!(purged, 1);
        assert!(!cfg_dir.join("history").exists());
        assert!(!cfg_dir.join("llama-server.log").exists());
        let _ = fs::remove_dir_all(&cfg_dir);
    }
}
