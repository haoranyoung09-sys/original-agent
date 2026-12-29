//! Local GGUF model discovery (Ollama blobs + standalone files) and llama-server lifecycle.

use std::fs::{self, File};
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde_json::Value;

pub const DEFAULT_LOCAL_CONTEXT_WINDOW: u32 = 32_768;

pub fn effective_local_context_window(configured: u32) -> u32 {
    if let Ok(raw) = std::env::var("ORIGINAL_LOCAL_CTX") {
        if let Ok(parsed) = raw.trim().parse::<u32>() {
            return parsed.clamp(2048, 262_144);
        }
    }
    configured.clamp(2048, 262_144)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredModel {
    pub display_name: String,
    pub model_id: String,
    pub gguf_path: PathBuf,
    pub size_bytes: u64,
    pub source: &'static str,
}

pub struct LocalServerGuard {
    child: Child,
    pub base_url: String,
    pub api_key: String,
}

impl Drop for LocalServerGuard {
    fn drop(&mut self) {
        crate::security::secure_zero_string(&mut self.api_key);
        terminate_server_child(&mut self.child);
    }
}

fn terminate_server_child(child: &mut Child) {
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &child.id().to_string(), "/T", "/F"])
            .output();
    }
    #[cfg(unix)]
    {
        let _ = crate::security::kill_process_group(child.id());
    }
    let _ = child.kill();
    let _ = child.wait();
}

pub(crate) fn sanitize_alias(alias: &str) -> String {
    let cleaned: String = alias.trim().chars().filter(|c| !c.is_control()).collect();
    if cleaned.is_empty() {
        return "local-model".into();
    }
    if cleaned.starts_with('-') {
        format!("model-{cleaned}")
    } else {
        cleaned
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    if bytes as f64 >= GIB {
        format!("{:.1} GB", bytes as f64 / GIB)
    } else {
        format!("{:.0} MB", (bytes as f64 / MIB).max(1.0))
    }
}

pub fn ollama_models_dir() -> Option<PathBuf> {
    if let Ok(v) = std::env::var("OLLAMA_MODELS") {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    dirs::home_dir().map(|h| h.join(".ollama").join("models"))
}

pub fn local_models_dir() -> Option<PathBuf> {
    crate::config::Config::config_dir()
        .ok()
        .map(|d| d.join("models"))
}

pub fn discover_local_models() -> Vec<DiscoveredModel> {
    let mut found = Vec::new();
    if let Some(dir) = ollama_models_dir() {
        found.extend(discover_ollama_models_in(&dir));
    }
    if let Some(dir) = local_models_dir() {
        found.extend(discover_gguf_dir_in(&dir));
    }
    found.sort_by(|a, b| a.model_id.cmp(&b.model_id));
    found
}

pub fn discover_ollama_models_in(models_root: &Path) -> Vec<DiscoveredModel> {
    let manifests_dir = models_root.join("manifests");
    let blobs_dir = models_root.join("blobs");
    if !manifests_dir.is_dir() || !blobs_dir.is_dir() {
        return Vec::new();
    }

    let mut files = Vec::new();
    collect_files_recursive(&manifests_dir, 0, &mut files);
    let mut models = Vec::new();
    for manifest_path in files {
        let Ok(rel) = manifest_path.strip_prefix(&manifests_dir) else {
            continue;
        };
        let Some(model_id) = format_ollama_manifest_rel(rel) else {
            continue;
        };
        let Some((blob_path, size_bytes)) = parse_ollama_manifest(&manifest_path, &blobs_dir)
        else {
            continue;
        };
        models.push(DiscoveredModel {
            display_name: format!(
                "{model_id} [Ollama 离线权重 · {}]",
                format_bytes(size_bytes)
            ),
            model_id,
            gguf_path: blob_path,
            size_bytes,
            source: "ollama",
        });
    }
    models
}

pub fn discover_gguf_dir_in(dir: &Path) -> Vec<DiscoveredModel> {
    if !dir.is_dir() {
        return Vec::new();
    }
    let mut files = Vec::new();
    collect_files_recursive(dir, 0, &mut files);
    let mut models = Vec::new();
    for path in files {
        let is_gguf = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("gguf"));
        if !is_gguf {
            continue;
        }
        let size_bytes = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let model_id = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("local-model")
            .to_string();
        models.push(DiscoveredModel {
            display_name: format!("{model_id} [本地 GGUF · {}]", format_bytes(size_bytes)),
            model_id,
            gguf_path: path,
            size_bytes,
            source: "gguf",
        });
    }
    models
}

fn collect_files_recursive(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 6 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let path = entry.path();
        if ft.is_dir() {
            collect_files_recursive(&path, depth + 1, out);
        } else if ft.is_file() {
            out.push(path);
        }
    }
}

fn format_ollama_manifest_rel(rel: &Path) -> Option<String> {
    let parts: Vec<String> = rel
        .components()
        .filter_map(|c| c.as_os_str().to_str().map(ToOwned::to_owned))
        .collect();
    if parts.len() < 2 {
        return None;
    }
    let tag = &parts[parts.len() - 1];
    let model = &parts[parts.len() - 2];
    if parts.len() >= 4 {
        let registry = &parts[0];
        let namespace = &parts[parts.len() - 3];
        if registry == "registry.ollama.ai" && namespace == "library" {
            return Some(format!("{model}:{tag}"));
        }
        if registry == "registry.ollama.ai" {
            return Some(format!("{namespace}/{model}:{tag}"));
        }
    }
    Some(format!("{model}:{tag}"))
}

fn is_valid_ollama_digest(digest: &str) -> bool {
    let Some((alg, hex)) = digest.split_once(':') else {
        return false;
    };
    !alg.is_empty()
        && alg.bytes().all(|b| b.is_ascii_alphanumeric())
        && !hex.is_empty()
        && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

fn parse_ollama_manifest(manifest_path: &Path, blobs_dir: &Path) -> Option<(PathBuf, u64)> {
    let raw = fs::read_to_string(manifest_path).ok()?;
    let json: Value = serde_json::from_str(&raw).ok()?;
    let layers = json.get("layers")?.as_array()?;
    let blobs_canon = fs::canonicalize(blobs_dir).ok()?;
    for layer in layers {
        let media = layer.get("mediaType").and_then(Value::as_str)?;
        if media == "application/vnd.ollama.image.model" {
            let digest = layer.get("digest").and_then(Value::as_str)?;
            if !is_valid_ollama_digest(digest) {
                continue;
            }
            let blob_name = digest.replace(':', "-");
            let blob_path = blobs_dir.join(blob_name);
            let Ok(blob_canon) = fs::canonicalize(&blob_path) else {
                continue;
            };
            if !blob_canon.starts_with(&blobs_canon) {
                continue;
            }
            if blob_path.is_file() {
                let size = layer
                    .get("size")
                    .and_then(Value::as_u64)
                    .or_else(|| fs::metadata(&blob_path).ok().map(|m| m.len()))
                    .unwrap_or(0);
                return Some((blob_path, size));
            }
        }
    }
    None
}

pub fn find_llama_server() -> Option<PathBuf> {
    if let Ok(custom) = std::env::var("ORIGINAL_LLAMA_SERVER") {
        let p = PathBuf::from(custom.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    let bin_name = if cfg!(windows) {
        "llama-server.exe"
    } else {
        "llama-server"
    };
    if let Ok(dir) = crate::config::Config::config_dir() {
        let managed = dir.join("bin").join(bin_name);
        if managed.is_file() {
            return Some(managed);
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(bin_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn allocate_local_port() -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").context("无法分配本地监听端口")?;
    let port = listener.local_addr()?.port();
    Ok(port)
}

fn log_file_path() -> Option<PathBuf> {
    crate::config::Config::config_dir()
        .ok()
        .map(|d| d.join("llama-server.log"))
}

fn tail_log(path: &Path, max_lines: usize) -> String {
    use std::io::{Read, Seek, SeekFrom};
    const MAX_TAIL_BYTES: u64 = 32 * 1024;
    let Ok(mut file) = File::open(path) else {
        return String::new();
    };
    if let Ok(meta) = file.metadata() {
        if meta.len() > MAX_TAIL_BYTES {
            let _ = file.seek(SeekFrom::End(-(MAX_TAIL_BYTES as i64)));
        }
    }
    let mut raw = Vec::new();
    let _ = file.take(MAX_TAIL_BYTES).read_to_end(&mut raw);
    let text = String::from_utf8_lossy(&raw);
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}

pub async fn start_llama_server(
    gguf_path: &Path,
    alias: &str,
    context_window: u32,
) -> Result<LocalServerGuard> {
    if !gguf_path.is_file() {
        bail!("找不到本地模型文件: {}", gguf_path.display());
    }
    let server_bin = find_llama_server().with_context(|| {
        let hint_dir = crate::config::Config::config_dir()
            .map(|d| d.join("bin"))
            .unwrap_or_else(|_| PathBuf::from("~/.original-agent/bin"));
        format!(
            "未找到 llama-server（无需运行 Ollama）。请下载预编译 llama.cpp（推荐 Windows Vulkan 或 CPU 版）并将其中的 llama-server{} 放到 {} 或加入 PATH（或设置 ORIGINAL_LLAMA_SERVER）",
            if cfg!(windows) { ".exe" } else { "" },
            hint_dir.display()
        )
    })?;

    let port = allocate_local_port()?;
    let ctx = effective_local_context_window(context_window);
    let safe_alias = sanitize_alias(alias);
    let ephemeral_key = crate::security::random_hex_token(32)?;
    let clean_gguf = crate::security::strip_verbatim_prefix(gguf_path);

    let log_path = if crate::security::no_record() {
        None
    } else {
        log_file_path()
    };
    let (stdout_cfg, stderr_cfg) = match &log_path {
        Some(lp) => {
            if let Some(parent) = lp.parent() {
                let _ = crate::security::ensure_private_dir(parent);
            }
            let open_res = {
                let mut opts = fs::OpenOptions::new();
                opts.write(true).create(true).truncate(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    opts.mode(0o600);
                }
                opts.open(lp)
            };
            if let Ok(f1) = open_res {
                let _ = crate::security::restrict_path_owner_only(lp, false);
                if let Ok(f2) = f1.try_clone() {
                    (Stdio::from(f1), Stdio::from(f2))
                } else {
                    (Stdio::null(), Stdio::null())
                }
            } else {
                (Stdio::null(), Stdio::null())
            }
        }
        None => (Stdio::null(), Stdio::null()),
    };

    let mut cmd = Command::new(&server_bin);
    crate::security::scrub_subprocess_env(&mut cmd);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    cmd.env("LLAMA_API_KEY", &ephemeral_key)
        .arg("-m")
        .arg(&clean_gguf)
        .args([
            "--host",
            "127.0.0.1",
            "--port",
            &port.to_string(),
            "--jinja",
            "-c",
            &ctx.to_string(),
            "--alias",
            &safe_alias,
        ])
        .stdin(Stdio::null())
        .stdout(stdout_cfg)
        .stderr(stderr_cfg);
    if let Ok(ngl) = std::env::var("ORIGINAL_LLAMA_NGL") {
        let trimmed = ngl.trim();
        if !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit()) {
            cmd.args(["-ngl", trimmed]);
        }
    }

    let mut child = cmd
        .spawn()
        .with_context(|| format!("启动 llama-server 失败: {}", server_bin.display()))?;

    let addr: SocketAddr = format!("127.0.0.1:{port}").parse()?;
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(2))
        .build()?;
    let health_url = format!("http://127.0.0.1:{port}/health");
    let deadline = Instant::now() + Duration::from_secs(90);

    eprintln!("正在通过 llama-server 加载本地模型 {safe_alias} (port {port})...");
    loop {
        if let Some(status) = child.try_wait()? {
            let tail = log_path
                .as_deref()
                .map(|p| tail_log(p, 12))
                .unwrap_or_default();
            bail!("llama-server 提前退出 ({status})\n{tail}");
        }
        if tokio::time::timeout(
            Duration::from_millis(150),
            tokio::net::TcpStream::connect(&addr),
        )
        .await
        .is_ok_and(|r| r.is_ok())
        {
            if let Ok(resp) = http
                .get(&health_url)
                .header("Authorization", format!("Bearer {ephemeral_key}"))
                .send()
                .await
            {
                if resp.status().is_success() {
                    return Ok(LocalServerGuard {
                        child,
                        base_url: format!("http://127.0.0.1:{port}/v1"),
                        api_key: ephemeral_key,
                    });
                }
            }
        }
        if Instant::now() >= deadline {
            terminate_server_child(&mut child);
            let tail = log_path
                .as_deref()
                .map(|p| tail_log(p, 12))
                .unwrap_or_default();
            bail!("等待 llama-server 就绪超时 (90s)\n{tail}");
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn discovers_ollama_manifest_and_blob() {
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("orig-ollama-test-{n}"));
        let manifest = root
            .join("manifests")
            .join("registry.ollama.ai")
            .join("library")
            .join("gemma4")
            .join("e4b");
        let blob = root.join("blobs").join("sha256-deadbeef");
        fs::create_dir_all(manifest.parent().unwrap()).unwrap();
        fs::create_dir_all(blob.parent().unwrap()).unwrap();
        fs::write(&blob, b"GGUF-mock-bytes").unwrap();
        fs::write(
            &manifest,
            r#"{"layers":[{"mediaType":"application/vnd.ollama.image.model","digest":"sha256:deadbeef","size":15}]}"#,
        )
        .unwrap();

        let models = discover_ollama_models_in(&root);
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].model_id, "gemma4:e4b");
        assert_eq!(models[0].gguf_path, blob);
        assert_eq!(models[0].size_bytes, 15);
        assert_eq!(models[0].source, "ollama");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn discovers_standalone_gguf_files() {
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("orig-gguf-test-{n}"));
        fs::create_dir_all(&root).unwrap();
        let file = root.join("Qwen3-8B-Q4_K_M.gguf");
        fs::write(&file, b"gguf").unwrap();
        fs::write(root.join("ignore.txt"), b"txt").unwrap();

        let models = discover_gguf_dir_in(&root);
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].model_id, "Qwen3-8B-Q4_K_M");
        assert_eq!(models[0].gguf_path, file);
        assert_eq!(models[0].source, "gguf");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_ollama_manifest_digest_path_traversal() {
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("orig-ollama-trav-{n}"));
        let manifest = root
            .join("manifests")
            .join("registry.ollama.ai")
            .join("library")
            .join("evil")
            .join("latest");
        let blobs = root.join("blobs");
        fs::create_dir_all(manifest.parent().unwrap()).unwrap();
        fs::create_dir_all(&blobs).unwrap();
        let outside_file = root.join("outside.gguf");
        fs::write(&outside_file, b"GGUF").unwrap();
        fs::write(
            &manifest,
            r#"{"layers":[{"mediaType":"application/vnd.ollama.image.model","digest":"../outside.gguf","size":4}]}"#,
        )
        .unwrap();

        let models = discover_ollama_models_in(&root);
        assert!(
            models.is_empty(),
            "traversal digest must be rejected, got: {models:?}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn sanitizes_llama_alias_against_flag_injection() {
        assert_eq!(sanitize_alias("--evil-flag"), "model---evil-flag");
        assert_eq!(sanitize_alias("qwen3:8b"), "qwen3:8b");
        assert_eq!(sanitize_alias("   "), "local-model");
    }

    #[tokio::test]
    async fn llama_server_receives_api_key_via_env_not_cli_args() {
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("orig-llama-env-{n}"));
        fs::create_dir_all(&dir).unwrap();
        let gguf = dir.join("dummy.gguf");
        fs::write(&gguf, b"GGUF").unwrap();
        let args_out = dir.join("argv.txt");
        let env_out = dir.join("env.txt");

        #[cfg(windows)]
        let fake_bin = {
            let p = dir.join("fake-llama.cmd");
            let script = format!(
                "@echo off\r\necho %* > \"{}\"\r\necho %LLAMA_API_KEY% > \"{}\"\r\nexit /b 1\r\n",
                args_out.display(),
                env_out.display()
            );
            fs::write(&p, script).unwrap();
            p
        };
        #[cfg(not(windows))]
        let fake_bin = {
            use std::os::unix::fs::PermissionsExt;
            let p = dir.join("fake-llama.sh");
            let script = format!(
                "#!/bin/sh\nprintf '%s' \"$*\" > '{}'\nprintf '%s' \"$LLAMA_API_KEY\" > '{}'\nexit 1\n",
                args_out.display(),
                env_out.display()
            );
            fs::write(&p, script).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
            p
        };

        std::env::set_var("ORIGINAL_LLAMA_SERVER", &fake_bin);
        let _ = start_llama_server(&gguf, "dummy", 4096).await;
        std::env::remove_var("ORIGINAL_LLAMA_SERVER");

        let argv_captured = fs::read_to_string(&args_out).unwrap_or_default();
        let env_captured = fs::read_to_string(&env_out).unwrap_or_default();
        let _ = fs::remove_dir_all(&dir);

        assert!(
            !argv_captured.contains("--api-key"),
            "CLI argv leaked --api-key to process table: {argv_captured}"
        );
        assert!(
            env_captured.trim().len() >= 64
                && env_captured.trim().bytes().all(|b| b.is_ascii_hexdigit()),
            "expected 64-hex LLAMA_API_KEY in subprocess env, got: {env_captured:?}"
        );
    }

    #[test]
    fn local_context_window_respects_override_and_bounds() {
        std::env::remove_var("ORIGINAL_LOCAL_CTX");
        assert_eq!(effective_local_context_window(512), 2048);
        assert_eq!(effective_local_context_window(16_384), 16_384);
        std::env::set_var("ORIGINAL_LOCAL_CTX", "8192");
        assert_eq!(effective_local_context_window(32_768), 8192);
        std::env::remove_var("ORIGINAL_LOCAL_CTX");
    }
}
