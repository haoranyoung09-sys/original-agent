//! Native C11 OS security hardening, secret protection, redaction, and fast byte scanning.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{bail, Context, Result};
#[cfg(windows)]
use base64::Engine as _;

const DPAPI_PREFIX: &str = "dpapi:";

pub const SENSITIVE_ENV_VARS: &[&str] = &[
    "ORIGINAL_API_KEY",
    "ANTHROPIC_API_KEY",
    "OPENAI_API_KEY",
    "DEEPSEEK_API_KEY",
    "CLAUDIUS_API_KEY",
    "LLAMA_API_KEY",
    "ORIGINAL_AGENT_HOST",
    "ORIGINAL_AGENT_HOST_TOKEN",
    "CLAUDIUS_DEBUG_STREAM",
];

pub const API_KEY_ENV_VARS: &[&str] = &[
    "ORIGINAL_API_KEY",
    "ANTHROPIC_API_KEY",
    "OPENAI_API_KEY",
    "DEEPSEEK_API_KEY",
    "CLAUDIUS_API_KEY",
];

static ALLOW_SENSITIVE_FILES: AtomicBool = AtomicBool::new(false);
static NO_RECORD_MODE: AtomicBool = AtomicBool::new(false);

pub fn set_allow_sensitive_files(allow: bool) {
    ALLOW_SENSITIVE_FILES.store(allow, Ordering::Relaxed);
}

pub fn allow_sensitive_files() -> bool {
    ALLOW_SENSITIVE_FILES.load(Ordering::Relaxed)
}

pub fn set_no_record(no_record: bool) {
    NO_RECORD_MODE.store(no_record, Ordering::Relaxed);
}

pub fn no_record() -> bool {
    NO_RECORD_MODE.load(Ordering::Relaxed)
}

extern "C" {
    fn orig_harden_process();
    fn orig_secure_zero(ptr: *mut std::ffi::c_void, len: usize);
    fn orig_ct_eq(a: *const u8, a_len: usize, b: *const u8, b_len: usize) -> i32;
    fn orig_csprng_bytes(out: *mut u8, len: usize) -> i32;
    #[cfg(windows)]
    fn orig_dpapi_protect(
        plain: *const u8,
        plain_len: usize,
        out_buf: *mut *mut u8,
        out_len: *mut usize,
    ) -> i32;
    #[cfg(windows)]
    fn orig_dpapi_unprotect(
        cipher: *const u8,
        cipher_len: usize,
        out_buf: *mut *mut u8,
        out_len: *mut usize,
    ) -> i32;
    #[cfg(windows)]
    fn orig_dpapi_free(buf: *mut u8, len: usize);
    #[cfg(windows)]
    fn orig_restrict_path_owner_only(wide_path: *const u16, is_dir: i32) -> i32;
    #[allow(dead_code)]
    fn orig_kill_process_group(pid: i32) -> i32;
}

/// Apply OS-level process hardening (disable core dumps / ptrace memory leaks / WER crash popups).
pub fn harden_process() {
    unsafe { orig_harden_process() };
}

/// Overwrite sensitive memory with zeroes using an unoptimizable C11/OS barrier.
pub fn secure_zero_bytes(buf: &mut [u8]) {
    if !buf.is_empty() {
        unsafe { orig_secure_zero(buf.as_mut_ptr().cast(), buf.len()) };
    }
}

/// Zeroize a `String`'s heap buffer before clearing it.
pub fn secure_zero_string(s: &mut String) {
    // SAFETY: We immediately clear the string after zeroing all initialized bytes.
    unsafe {
        let bytes = s.as_bytes_mut();
        secure_zero_bytes(bytes);
    }
    s.clear();
}

/// Constant-time equality comparison via C11 primitive.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    unsafe { orig_ct_eq(a.as_ptr(), a.len(), b.as_ptr(), b.len()) == 1 }
}

/// Generate `num_bytes` cryptographically secure random bytes encoded as lowercase hex.
pub fn random_hex_token(num_bytes: usize) -> Result<String> {
    let mut raw = vec![0u8; num_bytes];
    let rc = unsafe { orig_csprng_bytes(raw.as_mut_ptr(), raw.len()) };
    if rc != 0 {
        secure_zero_bytes(&mut raw);
        bail!("OS CSPRNG failed to generate random bytes");
    }
    let mut hex = String::with_capacity(num_bytes * 2);
    for b in &raw {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    secure_zero_bytes(&mut raw);
    Ok(hex)
}

/// Encrypt a secret for local storage (Windows DPAPI user-bound; Unix relies on 0600 permissions).
pub fn protect_secret_for_storage(plain: &str) -> Result<String> {
    if plain.is_empty() {
        return Ok(String::new());
    }
    #[cfg(windows)]
    {
        let mut out_ptr: *mut u8 = std::ptr::null_mut();
        let mut out_len: usize = 0;
        let rc = unsafe {
            orig_dpapi_protect(
                plain.as_ptr(),
                plain.len(),
                &mut out_ptr as *mut *mut u8,
                &mut out_len as *mut usize,
            )
        };
        if rc != 0 || out_ptr.is_null() {
            bail!("Windows DPAPI 加密凭据失败");
        }
        let encoded = unsafe {
            let slice = std::slice::from_raw_parts(out_ptr, out_len);
            let b64 = base64::engine::general_purpose::STANDARD.encode(slice);
            orig_dpapi_free(out_ptr, out_len);
            b64
        };
        Ok(format!("{DPAPI_PREFIX}{encoded}"))
    }
    #[cfg(not(windows))]
    {
        Ok(plain.to_string())
    }
}

/// Decrypt a stored secret (supports both Windows DPAPI `"dpapi:..."` and legacy plaintext).
pub fn unprotect_stored_secret(stored: &str) -> Result<String> {
    if let Some(b64) = stored.strip_prefix(DPAPI_PREFIX) {
        #[cfg(windows)]
        {
            let mut cipher = base64::engine::general_purpose::STANDARD
                .decode(b64.trim())
                .context("无法解码已加密的 API Key")?;
            let mut out_ptr: *mut u8 = std::ptr::null_mut();
            let mut out_len: usize = 0;
            let rc = unsafe {
                orig_dpapi_unprotect(
                    cipher.as_ptr(),
                    cipher.len(),
                    &mut out_ptr as *mut *mut u8,
                    &mut out_len as *mut usize,
                )
            };
            secure_zero_bytes(&mut cipher);
            if rc != 0 || out_ptr.is_null() {
                bail!("Windows DPAPI 解密 API Key 失败（可能属于其他用户或配置已损坏）；请重新 /login");
            }
            let plain_bytes = unsafe {
                let slice = std::slice::from_raw_parts(out_ptr, out_len);
                let vec = slice.to_vec();
                orig_dpapi_free(out_ptr, out_len);
                vec
            };
            let plain =
                String::from_utf8(plain_bytes).context("解密后的 API Key 不是有效 UTF-8")?;
            Ok(plain)
        }
        #[cfg(not(windows))]
        {
            let _ = b64;
            bail!("配置中的 API Key 使用了 Windows DPAPI 加密，无法在当前系统解密；请重新 /login");
        }
    } else {
        Ok(stored.to_string())
    }
}

/// Returns `true` if a stored key string is already DPAPI-protected.
pub fn is_protected_secret(stored: &str) -> bool {
    stored.starts_with(DPAPI_PREFIX)
}

/// Restrict an existing file or directory to owner-only access (Unix 0600/0700; Windows protected DACL).
pub fn restrict_path_owner_only(path: &Path, is_dir: bool) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if is_dir { 0o700 } else { 0o600 };
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
            .with_context(|| format!("设置权限失败: {}", path.display()))?;
        Ok(())
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let clean = strip_verbatim_prefix(path);
        let wide: Vec<u16> = clean
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let rc = unsafe { orig_restrict_path_owner_only(wide.as_ptr(), i32::from(is_dir)) };
        if rc != 0 {
            bail!(
                "设置 Windows 所有者 ACL 失败 (err {rc}): {}",
                clean.display()
            );
        }
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (path, is_dir);
        Ok(())
    }
}

/// Ensure a private directory exists with owner-only permissions.
pub fn ensure_private_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("创建目录失败: {}", dir.display()))?;
    let _ = restrict_path_owner_only(dir, true);
    Ok(())
}

/// Atomically write a private file (sibling temp file + owner-only permissions + rename).
pub fn atomic_write_private(path: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;
    let parent = path.parent().context("文件路径缺少父目录")?;
    ensure_private_dir(parent)?;

    let suffix = random_hex_token(8).unwrap_or_else(|_| format!("{}", std::process::id()));
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp_path = parent.join(format!(".{file_name}.tmp.{suffix}"));

    let write_res = (|| -> Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts
            .open(&tmp_path)
            .with_context(|| format!("创建临时文件失败: {}", tmp_path.display()))?;
        file.write_all(data)
            .with_context(|| format!("写入临时文件失败: {}", tmp_path.display()))?;
        file.sync_all()
            .with_context(|| format!("刷新临时文件失败: {}", tmp_path.display()))?;
        drop(file);
        let _ = restrict_path_owner_only(&tmp_path, false);
        std::fs::rename(&tmp_path, path)
            .with_context(|| format!("原子替换文件失败: {}", path.display()))?;
        let _ = restrict_path_owner_only(path, false);
        Ok(())
    })();

    if write_res.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    write_res
}

/// Kill an entire Unix process group (`-pid`). Returns true on success.
#[allow(dead_code)]
pub fn kill_process_group(pid: u32) -> bool {
    if pid <= 1 || pid > i32::MAX as u32 {
        return false;
    }
    unsafe { orig_kill_process_group(pid as i32) == 0 }
}

/// Fast SIMD binary-data check (NUL byte scan over first 8 KiB via pure-Rust `memchr`).
pub fn is_binary_bytes(buf: &[u8]) -> bool {
    let check = buf.len().min(8192);
    memchr::memchr(0, &buf[..check]).is_some()
}

/// Fast SIMD literal byte-substring search via pure-Rust `memchr::memmem`.
pub fn memmem_fast(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    memchr::memmem::find(haystack, needle)
}

/// Strip sensitive agent API keys and internal host tokens from subprocess environments.
pub fn scrub_subprocess_env(cmd: &mut Command) {
    for var in SENSITIVE_ENV_VARS {
        cmd.env_remove(var);
    }
}

/// Collect all non-empty API keys from environment variables (for complete secret redaction).
pub fn all_env_api_keys() -> Vec<String> {
    let mut keys = Vec::new();
    for var in API_KEY_ENV_VARS {
        if let Ok(v) = std::env::var(var) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                keys.push(trimmed.to_string());
            }
        }
    }
    keys.sort();
    keys.dedup();
    keys
}

/// Strip Windows verbatim path prefix (`\\?\C:\...` -> `C:\...`, `\\?\UNC\...` -> `\\...`)
/// for compatibility with external CLI tools like Python, Tesseract, and llama-server.
pub fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(s) = path.to_str() {
            if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
                return PathBuf::from(format!(r"\\{rest}"));
            }
            if let Some(rest) = s.strip_prefix(r"\\?\") {
                return PathBuf::from(rest);
            }
        }
    }
    path.to_path_buf()
}

/// Returns `true` if any path component is `.git` (case-insensitive).
pub fn is_git_internal_path(path: &Path) -> bool {
    path.components()
        .filter_map(|c| c.as_os_str().to_str())
        .any(|s| s.eq_ignore_ascii_case(".git"))
}

/// Returns `true` if `path` configures build/IDE/shell hooks that can execute arbitrary commands.
pub fn is_shell_gated_exec_config_path(path: &Path) -> bool {
    let components: Vec<String> = path
        .components()
        .filter_map(|c| c.as_os_str().to_str().map(|s| s.to_ascii_lowercase()))
        .collect();
    let Some(name) = components.last().map(String::as_str) else {
        return false;
    };
    if matches!(
        name,
        ".gitattributes"
            | ".bashrc"
            | ".bash_profile"
            | ".zshrc"
            | ".zprofile"
            | ".profile"
            | "microsoft.powershell_profile.ps1"
    ) {
        return true;
    }
    if components.len() >= 2 {
        let parent = components[components.len() - 2].as_str();
        if parent == ".cargo" && matches!(name, "config" | "config.toml") {
            return true;
        }
        if parent == ".vscode" && matches!(name, "tasks.json" | "launch.json" | "settings.json") {
            return true;
        }
    }
    false
}

/// Returns `true` if a path refers to a commonly sensitive secret/credential file.
pub fn is_sensitive_file_path(path: &Path) -> bool {
    let components: Vec<String> = path
        .components()
        .filter_map(|c| c.as_os_str().to_str().map(|s| s.to_ascii_lowercase()))
        .collect();
    for comp in &components {
        if matches!(
            comp.as_str(),
            ".ssh" | ".aws" | ".gnupg" | ".original-agent" | ".git" | ".kube" | ".docker"
        ) {
            return true;
        }
    }
    let Some(name_raw) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let name = name_raw.to_ascii_lowercase();

    // Allow common non-secret example templates.
    if matches!(
        name.as_str(),
        ".env.example" | ".env.sample" | ".env.template" | ".env.dist" | ".env.schema"
    ) || name.ends_with(".tfvars.example")
        || name.ends_with(".tfvars.sample")
        || name.ends_with(".tfvars.template")
    {
        return false;
    }

    if name == ".env" || name.starts_with(".env.") {
        return true;
    }

    if matches!(
        name.as_str(),
        "id_rsa"
            | "id_ed25519"
            | "id_ecdsa"
            | "id_dsa"
            | ".netrc"
            | "_netrc"
            | ".npmrc"
            | ".pypirc"
            | ".pgpass"
            | ".htpasswd"
            | ".git-credentials"
            | "credentials.json"
            | "application_default_credentials.json"
            | "kubeconfig"
            | ".terraformrc"
            | "terraform.rc"
            | "terraform.tfstate"
            | "terraform.tfstate.backup"
            | ".vault-token"
            | ".boto"
            | ".s3cfg"
            | "secrets.json"
            | "secrets.yaml"
            | "secrets.yml"
            | "secrets.toml"
            | "master.key"
    ) {
        return true;
    }

    if name.starts_with("service-account") && name.ends_with(".json") {
        return true;
    }

    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        if matches!(
            ext.to_ascii_lowercase().as_str(),
            "pem" | "key" | "p12" | "pfx" | "jks" | "keystore" | "kdbx" | "tfvars"
        ) {
            return true;
        }
    }

    false
}

fn is_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+' | b'/' | b'=')
}

fn redact_prefixed_tokens(input: &str, prefix: &str, min_tail_len: usize) -> String {
    let mut out = String::with_capacity(input.len());
    let mut idx = 0;
    let bytes = input.as_bytes();
    while let Some(rel) = input[idx..].find(prefix) {
        let start = idx + rel;
        // Require a non-token boundary before the prefix to reduce false positives.
        let boundary_ok = start == 0 || !is_token_char(bytes[start - 1]);
        let after_prefix = start + prefix.len();
        let mut end = after_prefix;
        while end < bytes.len() && is_token_char(bytes[end]) {
            end += 1;
        }
        let tail_len = end - after_prefix;
        if boundary_ok && tail_len >= min_tail_len {
            out.push_str(&input[idx..start]);
            out.push_str("[REDACTED]");
            idx = end;
        } else {
            out.push_str(&input[idx..after_prefix]);
            idx = after_prefix;
        }
    }
    out.push_str(&input[idx..]);
    out
}

fn redact_case_insensitive_header_value(input: &str, marker: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let marker_lower = marker.to_ascii_lowercase();
    let mut out = String::with_capacity(input.len());
    let mut idx = 0;
    let bytes = input.as_bytes();
    while let Some(rel) = lower[idx..].find(&marker_lower) {
        let start = idx + rel;
        let val_start = start + marker.len();
        out.push_str(&input[idx..val_start]);
        let mut p = val_start;
        while p < bytes.len() && matches!(bytes[p], b' ' | b'\t') {
            out.push(bytes[p] as char);
            p += 1;
        }
        // Check if value starts with a scheme like "Bearer " or "Basic " (case-insensitive)
        let rem_lower = &lower[p..];
        for scheme in ["bearer ", "basic ", "token "] {
            if rem_lower.starts_with(scheme) {
                out.push_str(&input[p..p + scheme.len()]);
                p += scheme.len();
                while p < bytes.len() && matches!(bytes[p], b' ' | b'\t') {
                    out.push(bytes[p] as char);
                    p += 1;
                }
                break;
            }
        }
        let token_start = p;
        while p < bytes.len() && is_token_char(bytes[p]) {
            p += 1;
        }
        if p > token_start {
            out.push_str("[REDACTED]");
            idx = p;
        } else {
            idx = token_start;
        }
    }
    out.push_str(&input[idx..]);
    out
}

fn redact_pem_blocks(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut idx = 0;
    while let Some(rel) = input[idx..].find("-----BEGIN ") {
        let start = idx + rel;
        let Some(header_end_rel) = input[start..].find("-----") else {
            break;
        };
        let header_after = start + header_end_rel + 5;
        let Some(second_dash) = input[header_after..].find("-----") else {
            break;
        };
        let header = &input[start..header_after + second_dash + 5];
        if !header.contains("PRIVATE KEY") {
            out.push_str(&input[idx..header_after + second_dash + 5]);
            idx = header_after + second_dash + 5;
            continue;
        }
        out.push_str(&input[idx..start]);
        out.push_str("[REDACTED PRIVATE KEY]");
        if let Some(end_rel) = input[header_after + second_dash + 5..].find("-----END ") {
            let end_start = header_after + second_dash + 5 + end_rel;
            if let Some(tail_dash) = input[end_start + 9..].find("-----") {
                idx = end_start + 9 + tail_dash + 5;
                continue;
            }
        }
        // Unterminated PEM block: redact through end of line / string.
        idx = input[start..]
            .find('\n')
            .map(|n| start + n)
            .unwrap_or(input.len());
    }
    out.push_str(&input[idx..]);
    out
}

fn redact_url_credentials(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut idx = 0;
    while let Some(rel) = input[idx..].find("://") {
        let scheme_end = idx + rel + 3;
        let rest = &input[scheme_end..];
        let limit = rest
            .find(['/', '?', '#', '"', '\'', '\\', ' ', '\t', '\n', '\r'])
            .unwrap_or(rest.len());
        let authority = &rest[..limit];
        if let Some(at) = authority.rfind('@') {
            if authority[..at].contains(':') {
                out.push_str(&input[idx..scheme_end]);
                out.push_str("[REDACTED]@");
                idx = scheme_end + at + 1;
                continue;
            }
        }
        out.push_str(&input[idx..scheme_end]);
        idx = scheme_end;
    }
    out.push_str(&input[idx..]);
    out
}

fn is_jwt_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')
}

fn redact_jwt_tokens(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut idx = 0;
    while let Some(rel) = input[idx..].find("eyJ") {
        let start = idx + rel;
        let boundary_ok = start == 0 || !is_token_char(bytes[start - 1]);
        if !boundary_ok {
            out.push_str(&input[idx..start + 3]);
            idx = start + 3;
            continue;
        }
        let mut p1 = start;
        while p1 < bytes.len() && is_jwt_char(bytes[p1]) {
            p1 += 1;
        }
        if p1 - start >= 10
            && p1 < bytes.len()
            && bytes[p1] == b'.'
            && input[p1 + 1..].starts_with("eyJ")
        {
            let s2 = p1 + 1;
            let mut p2 = s2;
            while p2 < bytes.len() && is_jwt_char(bytes[p2]) {
                p2 += 1;
            }
            if p2 - s2 >= 10 && p2 < bytes.len() && bytes[p2] == b'.' {
                let s3 = p2 + 1;
                let mut p3 = s3;
                while p3 < bytes.len() && is_jwt_char(bytes[p3]) {
                    p3 += 1;
                }
                if p3 - s3 >= 8 {
                    out.push_str(&input[idx..start]);
                    out.push_str("[REDACTED]");
                    idx = p3;
                    continue;
                }
            }
        }
        out.push_str(&input[idx..start + 3]);
        idx = start + 3;
    }
    out.push_str(&input[idx..]);
    out
}

/// Redact known secrets and common credential patterns IN-PLACE without corrupting JSON structure.
pub fn redact_secrets(text: &str, extra_secrets: &[String]) -> String {
    let mut result = text.to_string();

    // Sort longest-first so shorter substrings don't break matching of longer keys.
    let mut sorted: Vec<&str> = extra_secrets
        .iter()
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .collect();
    sorted.sort_by_key(|a| std::cmp::Reverse(a.len()));
    sorted.dedup();
    for secret in sorted {
        result = result.replace(secret, "[REDACTED]");
        if let Ok(escaped) = serde_json::to_string(secret) {
            let inner = &escaped[1..escaped.len().saturating_sub(1)];
            if inner != secret && !inner.is_empty() {
                result = result.replace(inner, "[REDACTED]");
            }
        }
    }

    result = redact_pem_blocks(&result);
    result = redact_url_credentials(&result);
    result = redact_jwt_tokens(&result);

    // Common API key / token prefixes.
    for (prefix, min_tail) in [
        ("sk-ant-", 16),
        ("sk-proj-", 16),
        ("sk_live_", 16),
        ("rk_live_", 16),
        ("sk-", 16),
        ("ghp_", 20),
        ("gho_", 20),
        ("ghu_", 20),
        ("ghs_", 20),
        ("ghr_", 20),
        ("github_pat_", 20),
        ("glpat-", 16),
        ("hf_", 20),
        ("npm_", 20),
        ("pypi-", 20),
        ("SG.", 20),
        ("AKIA", 16),
        ("AIza", 30),
        ("xoxb-", 16),
        ("xoxp-", 16),
        ("xoxa-", 16),
        ("xoxr-", 16),
        ("xoxs-", 16),
    ] {
        result = redact_prefixed_tokens(&result, prefix, min_tail);
    }

    // Header / scheme tokens redacted in-place so JSON payloads remain intact.
    for marker in [
        "authorization:",
        "x-api-key:",
        "x-goog-api-key:",
        "api-key:",
        "bearer ",
        "basic ",
    ] {
        result = redact_case_insensitive_header_value(&result, marker);
    }

    result
}

/// Scrub accidental credentials from tool outputs before sending them to cloud LLM APIs,
/// unless `--allow-sensitive-files` was explicitly passed.
pub fn redact_outbound_tool_output(text: &str) -> String {
    if allow_sensitive_files() {
        return text.to_string();
    }
    redact_secrets(text, &all_env_api_keys())
}

/// Returns `true` if `text` contains any known env key or recognizable credential pattern.
pub fn contains_potential_secret(text: &str) -> bool {
    let env_keys = all_env_api_keys();
    redact_secrets(text, &env_keys) != text
}

/// Strip ANSI/OSC/DCS terminal escape sequences and dangerous control characters from untrusted text.
/// Preserves printable text, Unicode, `\n`, `\r`, and `\t`.
pub fn sanitize_terminal_text(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            i += 1;
            if i >= bytes.len() {
                break;
            }
            match bytes[i] {
                // CSI: ESC [ ... final byte 0x40..=0x7e
                b'[' => {
                    i += 1;
                    while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                        i += 1;
                    }
                    if i < bytes.len() {
                        i += 1;
                    }
                }
                // OSC / DCS / SOS / PM / APC: terminated by BEL (0x07) or ST (ESC \)
                b']' | b'P' | b'X' | b'^' | b'_' => {
                    i += 1;
                    while i < bytes.len() {
                        if bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                }
                // Two-byte escape sequence
                _ => {
                    i += 1;
                }
            }
            continue;
        }
        // Decode next valid UTF-8 char
        let ch = text[i..].chars().next().unwrap();
        let ch_len = ch.len_utf8();
        if ch == '\n' || ch == '\r' || ch == '\t' || !ch.is_control() {
            out.push(ch);
        }
        i += ch_len;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn c11_csprng_generates_unique_hex_tokens() {
        let a = random_hex_token(32).unwrap();
        let b = random_hex_token(32).unwrap();
        assert_eq!(a.len(), 64);
        assert_eq!(b.len(), 64);
        assert!(a.bytes().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn c11_constant_time_eq_and_secure_zero() {
        assert!(constant_time_eq(b"secret-token", b"secret-token"));
        assert!(!constant_time_eq(b"secret-token", b"secret-tokeN"));
        assert!(!constant_time_eq(b"short", b"longer"));

        let mut buf = b"super-secret-api-key".to_vec();
        secure_zero_bytes(&mut buf);
        assert!(buf.iter().all(|&b| b == 0));

        let mut s = String::from("another-secret");
        secure_zero_string(&mut s);
        assert!(s.is_empty());
    }

    #[test]
    fn c11_memmem_and_binary_detection() {
        assert!(!is_binary_bytes(
            b"hello utf8 text \xe4\xb8\xad\xe6\x96\x87"
        ));
        assert!(is_binary_bytes(b"ELF\x00binary"));
        assert_eq!(memmem_fast(b"hello world", b"world"), Some(6));
        assert_eq!(memmem_fast(b"hello world", b"h"), Some(0));
        assert_eq!(memmem_fast(b"hello world", b"missing"), None);
        assert_eq!(memmem_fast(b"ab", b"abc"), None);
        assert_eq!(memmem_fast(b"abc", b""), Some(0));
        assert_eq!(
            memmem_fast("前缀目标后缀".as_bytes(), "目标".as_bytes()),
            Some("前缀".len())
        );
    }

    #[test]
    fn dpapi_or_storage_roundtrip_and_tamper_detection() {
        let secret = "sk-ant-api03-test-secret-value-12345";
        let stored = protect_secret_for_storage(secret).unwrap();
        #[cfg(windows)]
        {
            assert!(stored.starts_with(DPAPI_PREFIX));
            assert!(!stored.contains(secret));
            // Tampering with ciphertext must fail decryption.
            let tampered = format!("{DPAPI_PREFIX}AAAA");
            assert!(unprotect_stored_secret(&tampered).is_err());
        }
        assert_eq!(unprotect_stored_secret(&stored).unwrap(), secret);
        // Legacy plaintext continues to load seamlessly.
        assert_eq!(
            unprotect_stored_secret("legacy-plain").unwrap(),
            "legacy-plain"
        );
    }

    #[test]
    fn atomic_write_private_and_owner_only_acl() {
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("orig-sec-acl-{n}"));
        let file = dir.join("secret.json");
        atomic_write_private(&file, b"{\"ok\":true}").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{\"ok\":true}");
        // Overwriting atomically succeeds too.
        atomic_write_private(&file, b"{\"ok\":2}").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{\"ok\":2}");
        restrict_path_owner_only(&file, false).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn redacts_secrets_in_place_without_destroying_json() {
        let turn = serde_json::json!([
            {"role": "user", "content": "Fix Authorization: Bearer secret123 and sk-ant-abcdefghijklmnopqrstuv"},
            {"role": "assistant", "content": "Use https://admin:hunter2@db.internal/app and AKIAIOSFODNN7EXAMPLE"}
        ])
        .to_string();
        let redacted = redact_secrets(&turn, &["custom-key-xyz".into()]);
        // Must remain valid JSON!
        let parsed: serde_json::Value = serde_json::from_str(&redacted).unwrap();
        let u = parsed[0]["content"].as_str().unwrap();
        let a = parsed[1]["content"].as_str().unwrap();
        assert!(!u.contains("secret123"), "{u}");
        assert!(!u.contains("sk-ant-abc"), "{u}");
        assert!(u.contains("[REDACTED]"), "{u}");
        assert!(!a.contains("hunter2"), "{a}");
        assert!(!a.contains("AKIAIOSFODNN7EXAMPLE"), "{a}");
        assert!(a.contains("db.internal"), "{a}");
    }

    #[test]
    fn redacts_pem_private_keys() {
        let text = "before\n-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA\n-----END RSA PRIVATE KEY-----\nafter";
        let out = redact_secrets(text, &[]);
        assert!(out.contains("[REDACTED PRIVATE KEY]"));
        assert!(!out.contains("MIIEowIBAAKCAQEA"));
        assert!(out.contains("before") && out.contains("after"));
    }

    #[test]
    fn sanitizes_terminal_escape_and_osc_7700_injection() {
        let evil = "ok\x1b]7700;shell=1\x07\x1b[31mred\x1b[0m\x1b]52;c;YWJj\x1b\\end\x07!";
        let clean = sanitize_terminal_text(evil);
        assert_eq!(clean, "okredend!");
        assert_eq!(sanitize_terminal_text("a\nb\tc\r\n中"), "a\nb\tc\r\n中");
    }

    #[test]
    fn sensitive_file_detection_blocks_secrets_but_allows_examples() {
        assert!(is_sensitive_file_path(Path::new(".env")));
        assert!(is_sensitive_file_path(Path::new("config/.env.production")));
        assert!(is_sensitive_file_path(Path::new("keys/server.pem")));
        assert!(is_sensitive_file_path(Path::new("id_rsa")));
        assert!(is_sensitive_file_path(Path::new(".ssh/config")));
        assert!(is_sensitive_file_path(Path::new("credentials.json")));
        assert!(!is_sensitive_file_path(Path::new(".env.example")));
        assert!(!is_sensitive_file_path(Path::new(".env.template")));
        assert!(!is_sensitive_file_path(Path::new("src/main.rs")));
        assert!(!is_sensitive_file_path(Path::new("config.json")));
    }

    #[test]
    fn sensitive_file_detection_blocks_cloud_native_and_git_configs() {
        assert!(is_sensitive_file_path(Path::new(".git/config")));
        assert!(is_sensitive_file_path(Path::new(".kube/config")));
        assert!(is_sensitive_file_path(Path::new("deploy/kubeconfig")));
        assert!(is_sensitive_file_path(Path::new(".docker/config.json")));
        assert!(is_sensitive_file_path(Path::new(".terraformrc")));
        assert!(is_sensitive_file_path(Path::new("infra/terraform.tfstate")));
        assert!(is_sensitive_file_path(Path::new(
            "infra/terraform.tfstate.backup"
        )));
        assert!(is_sensitive_file_path(Path::new("infra/prod.tfvars")));
        assert!(is_sensitive_file_path(Path::new(
            "gcloud/application_default_credentials.json"
        )));
        assert!(!is_sensitive_file_path(Path::new(
            "infra/terraform.tfvars.example"
        )));
    }

    #[test]
    fn redacts_jwt_gitlab_hf_npm_pypi_and_stripe_tokens() {
        let jwt = [
            "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9",
            "eyJzdWIiOiIxMjM0NTY3ODkwIiwibmFtZSI6IkpvaG4ifQ",
            "SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c",
        ]
        .join(".");
        // Construct fake test tokens at runtime to avoid triggering secret scanners on literals.
        let gitlab = format!("{}{}", "glpat-", "abcdefghij1234567890");
        let hf = format!("{}{}", "hf_", "abcdefghijklmnopqrstuvwxyz1234");
        let npm = format!("{}{}", "npm_", "abcdefghijklmnopqrstuvwxyz1234");
        let pypi = format!("{}{}", "pypi-", "abcdefghijklmnopqrstuvwxyz1234");
        let stripe = format!("{}{}", "sk_live_", "abcdefghijklmnopqrstuvwx");
        let payload = serde_json::json!({
            "jwt": jwt,
            "gitlab": gitlab,
            "hf": hf,
            "npm": npm,
            "pypi": pypi,
            "stripe": stripe,
            "goog": "X-Goog-Api-Key: secretGoogKey123456",
            "benign": "eyJ_not_a_jwt and normal_identifier"
        })
        .to_string();

        let out = redact_secrets(&payload, &[]);
        let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["jwt"], "[REDACTED]");
        assert_eq!(parsed["gitlab"], "[REDACTED]");
        assert_eq!(parsed["hf"], "[REDACTED]");
        assert_eq!(parsed["npm"], "[REDACTED]");
        assert_eq!(parsed["pypi"], "[REDACTED]");
        assert_eq!(parsed["stripe"], "[REDACTED]");
        assert!(parsed["goog"].as_str().unwrap().contains("[REDACTED]"));
        assert_eq!(parsed["benign"], "eyJ_not_a_jwt and normal_identifier");
    }
}
