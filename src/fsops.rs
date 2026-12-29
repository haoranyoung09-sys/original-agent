//! Pure workspace file ops for vibe coding tools (no network, no shell).

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use base64::Engine as _;

use crate::workspace::resolve_in_workspace;

const MAX_GREP_HITS: usize = 80;
const MAX_GREP_FILE_BYTES: u64 = 2_000_000;
const MAX_TEXT_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_GLOB_RESULTS: usize = 200;
const MAX_TREE_ENTRIES: usize = 120;
const MAX_TREE_DEPTH: usize = 4;

fn ensure_not_sensitive(root: &Path, resolved: &Path) -> Result<()> {
    if !crate::security::allow_sensitive_files()
        && crate::security::is_sensitive_file_path(resolved)
    {
        bail!(
            "为保护用户隐私与凭据安全，已阻止访问敏感文件: {}（如确需访问请使用 --allow-sensitive-files 启动）",
            display_rel(root, resolved)
        );
    }
    Ok(())
}

fn ensure_safe_mutation_target(root: &Path, resolved: &Path) -> Result<()> {
    if crate::security::is_git_internal_path(resolved) {
        bail!(
            "出于安全考虑，文件工具禁止直接修改 .git 目录内部文件: {}",
            display_rel(root, resolved)
        );
    }
    ensure_not_sensitive(root, resolved)?;
    if !crate::shell::raw_shell_enabled()
        && crate::security::is_shell_gated_exec_config_path(resolved)
    {
        bail!(
            "Shell 权限未开启时禁止修改可执行构建或编辑器钩子配置: {}（如确需修改请开启 --allow-shell 或 /shell on）",
            display_rel(root, resolved)
        );
    }
    Ok(())
}

fn read_text_file_bounded(resolved: &Path, label: &str) -> Result<String> {
    let meta =
        fs::metadata(resolved).with_context(|| format!("{label} failed {}", resolved.display()))?;
    anyhow::ensure!(
        meta.len() <= MAX_TEXT_FILE_BYTES,
        "{label} refused: {} is {} bytes (limit {} MiB)",
        resolved.display(),
        meta.len(),
        MAX_TEXT_FILE_BYTES / (1024 * 1024)
    );
    fs::read_to_string(resolved).with_context(|| format!("{label} failed {}", resolved.display()))
}

fn is_symlink_or_reparse(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

fn spawn_python_worker(script: &str) -> Result<std::process::Child> {
    use std::process::{Command, Stdio};

    #[cfg(windows)]
    let candidates: &[(&str, &[&str])] = &[("python", &[]), ("py", &["-3"]), ("python3", &[])];
    #[cfg(not(windows))]
    let candidates: &[(&str, &[&str])] = &[("python3", &[]), ("python", &[])];

    let mut last_err = None;
    for (bin, prefix) in candidates {
        let mut cmd = Command::new(bin);
        crate::security::scrub_subprocess_env(&mut cmd);
        cmd.args(*prefix)
            .args(["-I", "-X", "utf8", "-c", script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        match cmd.spawn() {
            Ok(child) => return Ok(child),
            Err(e) => last_err = Some(e),
        }
    }
    Err(anyhow::anyhow!(
        "Office dependency: Python 3 interpreter ('python3'/'python') is required ({})",
        last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "not found".into())
    ))
}

fn run_tesseract_ocr(path: &Path, timeout: std::time::Duration) -> Result<String> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let clean_path = crate::security::strip_verbatim_prefix(path);
    let mut cmd = Command::new("tesseract");
    crate::security::scrub_subprocess_env(&mut cmd);
    let mut child = cmd
        .arg(&clean_path)
        .args(["stdout", "-l", "chi_sim+eng"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Install Tesseract OCR and chi_sim + eng language data")?;

    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let out_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.take(16 * 1024 * 1024).read_to_end(&mut buf);
        buf
    });
    let err_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.take(256 * 1024).read_to_end(&mut buf);
        buf
    });

    let start = Instant::now();
    let start_epoch = crate::shell::cancel_epoch();
    let status = loop {
        if crate::shell::cancel_epoch() != start_epoch {
            crate::shell::terminate_child_tree(&mut child);
            bail!("OCR interrupted by user (Ctrl+C)");
        }
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if start.elapsed() >= timeout {
            crate::shell::terminate_child_tree(&mut child);
            bail!("OCR timeout: exceeded {timeout:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    };

    let out_bytes = out_handle.join().unwrap_or_default();
    let err_bytes = err_handle.join().unwrap_or_default();
    let diagnostics = String::from_utf8_lossy(&err_bytes);
    anyhow::ensure!(
        status.success() && !diagnostics.contains("Failed loading language"),
        "OCR failed: {diagnostics}"
    );
    Ok(String::from_utf8(out_bytes)?)
}

#[derive(Debug, Clone)]
pub struct ReadRange {
    pub offset: Option<usize>,
    pub limit: Option<usize>,
}

fn extension(path: &Path) -> String {
    path.extension()
        .and_then(|v| v.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
}

fn office_bytes(path: &Path, content: Option<&str>) -> Result<Vec<u8>> {
    run_office_worker(
        path,
        content,
        include_str!("office.py"),
        std::time::Duration::from_secs(60),
    )
}

fn run_office_worker(
    path: &Path,
    content: Option<&str>,
    script: &str,
    timeout: std::time::Duration,
) -> Result<Vec<u8>> {
    use std::io::{Read, Write};
    use std::time::{Duration, Instant};
    let clean_path = crate::security::strip_verbatim_prefix(path);
    let request = serde_json::to_vec(&serde_json::json!({
        "version": 1, "operation": if content.is_some() { "write" } else { "read" },
        "path": clean_path, "content": content
    }))?;
    let mut child = spawn_python_worker(script)?;
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let writer = std::thread::spawn(move || {
        let res = stdin.write_all(&request);
        drop(stdin);
        res
    });
    let reader = std::thread::spawn(move || {
        let mut data = Vec::new();
        stdout.take(64 * 1024 * 1024 + 1).read_to_end(&mut data)?;
        Ok::<_, std::io::Error>(data)
    });
    let err_reader = std::thread::spawn(move || {
        let mut data = Vec::new();
        let _ = stderr.take(64 * 1024).read_to_end(&mut data);
        data
    });
    let start = Instant::now();
    let start_epoch = crate::shell::cancel_epoch();
    let status = loop {
        if crate::shell::cancel_epoch() != start_epoch {
            crate::shell::terminate_child_tree(&mut child);
            bail!("Office worker interrupted by user (Ctrl+C)");
        }
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if start.elapsed() >= timeout {
            crate::shell::terminate_child_tree(&mut child);
            bail!("Office timeout: exceeded {timeout:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let write_res = writer
        .join()
        .map_err(|_| anyhow::anyhow!("Office input worker failed"))?;
    let data = reader
        .join()
        .map_err(|_| anyhow::anyhow!("Office output worker failed"))??;
    let stderr_bytes = err_reader.join().unwrap_or_default();
    anyhow::ensure!(
        data.len() <= 64 * 1024 * 1024,
        "Office response exceeds 64 MiB"
    );
    // Parse Python's JSON response BEFORE surfacing BrokenPipe from stdin write, so early
    // errors (e.g. missing python-docx/python-pptx) always report the true diagnostic.
    let parsed: std::result::Result<serde_json::Value, _> = serde_json::from_slice(&data);
    if let Ok(response) = parsed {
        anyhow::ensure!(response["version"] == 1, "Unsupported Office response");
        if !status.success() {
            bail!(
                "Office {}: {}",
                response["error"]["kind"],
                response["error"]["message"]
            );
        }
        write_res.context("Office input write failed")?;
        let value = response["result"]
            .as_str()
            .context("Missing Office result")?;
        if content.is_none() {
            return Ok(value.as_bytes().to_vec());
        }
        if let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(value.trim()) {
            return Ok(decoded);
        }
        anyhow::ensure!(
            value.len() % 2 == 0 && value.bytes().all(|b| b.is_ascii_hexdigit()),
            "Invalid Office binary result"
        );
        return (0..value.len())
            .step_by(2)
            .map(|i| Ok(u8::from_str_radix(&value[i..i + 2], 16)?))
            .collect();
    }
    if let Err(e) = write_res {
        if e.kind() != std::io::ErrorKind::BrokenPipe {
            return Err(e).context("Office input write failed");
        }
    }
    let stderr_text = String::from_utf8_lossy(&stderr_bytes);
    bail!(
        "Invalid Office JSON response (exit {status}){}",
        if stderr_text.trim().is_empty() {
            String::new()
        } else {
            format!(": {}", stderr_text.trim())
        }
    );
}

pub fn read_text(root: &Path, path: &str, range: ReadRange) -> Result<String> {
    let resolved = resolve_in_workspace(root, path)?;
    ensure_not_sensitive(root, &resolved)?;
    let content = match extension(&resolved).as_str() {
        "docx" | "pptx" => String::from_utf8(office_bytes(&resolved, None)?)?,
        "png" | "jpg" | "jpeg" | "bmp" | "tif" | "tiff" => {
            run_tesseract_ocr(&resolved, std::time::Duration::from_secs(60))?
        }
        _ => read_text_file_bounded(&resolved, "read")?,
    };
    let lines: Vec<&str> = content.lines().collect();
    let start = range.offset.unwrap_or(1).saturating_sub(1);
    let end = match range.limit {
        Some(lim) => start.saturating_add(lim).min(lines.len()),
        None => lines.len(),
    };
    if start >= lines.len() {
        return Ok(format!(
            "(file has {} lines; offset {} is past EOF)",
            lines.len(),
            start + 1
        ));
    }
    let mut out = String::new();
    for (i, line) in lines[start..end].iter().enumerate() {
        if range.limit.is_none() && i > 0 && out.len() + line.len() + 8 > 12_000 {
            out.push_str(&format!(
                "… {} lines remain. Read with offset={} to continue.",
                end - start - i,
                start + i + 1
            ));
            break;
        }
        out.push_str(&format!("{:>6}|{}\n", start + i + 1, line));
    }
    Ok(truncate_chars(&out, 80_000))
}

pub fn write_text(root: &Path, path: &str, content: &str) -> Result<String> {
    let resolved = resolve_in_workspace(root, path)?;
    ensure_safe_mutation_target(root, &resolved)?;
    if let Some(parent) = resolved.parent() {
        fs::create_dir_all(parent).with_context(|| format!("mkdir {}", parent.display()))?;
    }
    let bytes = match extension(&resolved).as_str() {
        "docx" | "pptx" => office_bytes(&resolved, Some(content))?,
        _ => content.as_bytes().to_vec(),
    };
    let size = bytes.len();
    crate::changes::apply(vec![(resolved.clone(), bytes)])
        .with_context(|| format!("write failed {}", resolved.display()))?;
    Ok(format!(
        "wrote {} bytes to {}",
        size,
        display_rel(root, &resolved)
    ))
}

pub fn edit_once(root: &Path, path: &str, old_str: &str, new_str: &str) -> Result<String> {
    if old_str.is_empty() {
        bail!("old_str must not be empty");
    }
    let resolved = resolve_in_workspace(root, path)?;
    ensure_safe_mutation_target(root, &resolved)?;
    let content = read_text_file_bounded(&resolved, "edit read")?;
    let matches = content.matches(old_str).count();
    if matches == 0 {
        bail!("old_str not found in file (make sure it matches exactly, including whitespace)");
    }
    if matches > 1 {
        bail!(
            "old_str found {matches} times; provide a unique snippet so exactly one match is replaced"
        );
    }
    let updated = content.replacen(old_str, new_str, 1);
    crate::changes::apply(vec![(resolved.clone(), updated.into_bytes())])
        .with_context(|| format!("edit write failed {}", resolved.display()))?;
    Ok(format!(
        "edited {} (1 replacement)",
        display_rel(root, &resolved)
    ))
}

#[derive(Debug, Clone)]
pub struct FileEdit {
    pub path: String,
    pub old_str: String,
    pub new_str: String,
}

/// Apply multiple unique str-replaces across one or more files.
/// Validates every edit first, then writes — all-or-nothing for the batch.
pub fn multi_edit(root: &Path, edits: &[FileEdit]) -> Result<String> {
    if edits.is_empty() {
        bail!("edits must not be empty");
    }
    if edits.len() > 40 {
        bail!("too many edits in one batch (max 40)");
    }

    use std::collections::BTreeMap;
    let mut by_path: BTreeMap<PathBuf, (String, String)> = BTreeMap::new();
    let mut counts: BTreeMap<PathBuf, usize> = BTreeMap::new();

    for (idx, edit) in edits.iter().enumerate() {
        if edit.old_str.is_empty() {
            bail!("edits[{idx}].old_str must not be empty");
        }
        let resolved = resolve_in_workspace(root, &edit.path)?;
        ensure_safe_mutation_target(root, &resolved)?;
        if !by_path.contains_key(&resolved) {
            let content =
                read_text_file_bounded(&resolved, &format!("multi_edit read (edits[{idx}])"))?;
            by_path.insert(resolved.clone(), (display_rel(root, &resolved), content));
        }
        let entry = by_path.get_mut(&resolved).expect("just inserted");
        let matches = entry.1.matches(&edit.old_str).count();
        if matches == 0 {
            bail!("edits[{idx}] old_str not found in {}", entry.0);
        }
        if matches > 1 {
            bail!(
                "edits[{idx}] old_str found {matches} times in {}; need a unique snippet",
                entry.0
            );
        }
        entry.1 = entry.1.replacen(&edit.old_str, &edit.new_str, 1);
        *counts.entry(resolved).or_insert(0) += 1;
    }

    crate::changes::apply(
        by_path
            .iter()
            .map(|(p, (_, next))| (p.clone(), next.as_bytes().to_vec()))
            .collect(),
    )?;
    let mut report = Vec::new();
    for (path, (rel, _next)) in &by_path {
        report.push(format!(
            "{}: {} replacement(s)",
            rel,
            counts.get(path).copied().unwrap_or(0)
        ));
    }
    Ok(format!(
        "multi_edit ok — {} file(s)\n{}",
        by_path.len(),
        report.join("\n")
    ))
}

pub fn glob_files(root: &Path, pattern: &str) -> Result<String> {
    let pattern = pattern.trim();
    if pattern.is_empty() {
        bail!("pattern must not be empty");
    }
    if pattern.contains("..") {
        bail!("pattern must not contain '..'");
    }
    let mut matches = Vec::new();
    walk_collect(root, root, 0, &mut |path, rel| {
        if matches.len() >= MAX_GLOB_RESULTS {
            return;
        }
        let rel_str = rel.to_string_lossy();
        if glob_match(pattern, &rel_str.replace('\\', "/")) {
            matches.push(rel_str.replace('\\', "/"));
        }
        let _ = path;
    })?;
    matches.sort();
    if matches.is_empty() {
        Ok(format!("(no files matched `{pattern}`)"))
    } else {
        let truncated = matches.len() >= MAX_GLOB_RESULTS;
        let mut out = matches.join("\n");
        if truncated {
            out.push_str(&format!("\n…(truncated at {MAX_GLOB_RESULTS})"));
        }
        Ok(out)
    }
}

fn match_preview(line: &str, pos: usize, query: &str) -> String {
    let start = line[..pos]
        .char_indices()
        .rev()
        .nth(59)
        .map_or(0, |(n, _)| n);
    let end = line[pos + query.len()..]
        .char_indices()
        .nth(100)
        .map_or(line.len(), |(n, _)| pos + query.len() + n);
    format!(
        "{}{}{}",
        if start > 0 { "…" } else { "" },
        &line[start..end],
        if end < line.len() { "…" } else { "" }
    )
}

pub fn grep_workspace(root: &Path, query: &str, glob_pat: Option<&str>) -> Result<String> {
    let query = query.trim();
    if query.is_empty() {
        bail!("query must not be empty");
    }
    if query.chars().count() > 200 {
        bail!("query too long (max 200 chars)");
    }
    let mut hits = Vec::new();
    let mut files_scanned = 0usize;
    walk_collect(root, root, 0, &mut |path, rel| {
        if hits.len() >= MAX_GREP_HITS {
            return;
        }
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if let Some(pat) = glob_pat {
            if !glob_match(pat, &rel_str) {
                return;
            }
        }
        if !crate::security::allow_sensitive_files()
            && crate::security::is_sensitive_file_path(path)
        {
            return;
        }
        let meta = match fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(_) => return,
        };
        if !meta.is_file() || meta.len() > MAX_GREP_FILE_BYTES {
            return;
        }
        let Ok(bytes) = fs::read(path) else {
            return;
        };
        // Fast C11 binary check + literal byte prefilter avoids UTF-8 decoding and
        // line splitting for non-matching or binary files.
        if crate::security::is_binary_bytes(&bytes) {
            return;
        }
        files_scanned += 1;
        if crate::security::memmem_fast(&bytes, query.as_bytes()).is_none() {
            return;
        }
        let Ok(content) = std::str::from_utf8(&bytes) else {
            return;
        };
        for (i, line) in content.lines().enumerate() {
            if hits.len() >= MAX_GREP_HITS {
                break;
            }
            if let Some(pos) = line.find(query) {
                let preview = match_preview(line, pos, query);
                hits.push(format!("{rel_str}:{}:{preview}", i + 1));
            }
        }
    })?;
    if hits.is_empty() {
        Ok(format!(
            "(no matches for `{query}` in {files_scanned} text file(s))"
        ))
    } else {
        let truncated = hits.len() >= MAX_GREP_HITS;
        let mut out = format!(
            "{} hit(s) in scan of ~{} text file(s)\n{}",
            hits.len(),
            files_scanned,
            hits.join("\n")
        );
        if truncated {
            out.push_str(&format!("\n…(truncated at {MAX_GREP_HITS} hits)"));
        }
        Ok(out)
    }
}

pub fn project_overview(root: &Path) -> Result<String> {
    let mut out = String::new();
    out.push_str(&format!("workspace: {}\n", root.display()));

    let markers = [
        ("Cargo.toml", "Rust (Cargo)"),
        ("package.json", "Node (npm/pnpm/yarn)"),
        ("pyproject.toml", "Python (pyproject)"),
        ("requirements.txt", "Python (requirements)"),
        ("go.mod", "Go"),
        ("pom.xml", "Java (Maven)"),
        ("build.gradle", "Java/Kotlin (Gradle)"),
        ("Gemfile", "Ruby"),
        ("composer.json", "PHP"),
        ("CMakeLists.txt", "C/C++ (CMake)"),
    ];
    let mut kinds = Vec::new();
    for (file, label) in markers {
        if root.join(file).is_file() {
            kinds.push(label);
        }
    }
    if kinds.is_empty() {
        out.push_str("project: (no common manifest detected)\n");
    } else {
        out.push_str(&format!("project: {}\n", kinds.join(", ")));
    }

    let mut entries = Vec::new();
    collect_tree(root, root, 0, &mut entries)?;
    out.push_str("tree:\n");
    if entries.is_empty() {
        out.push_str("  (empty)\n");
    } else {
        for line in &entries {
            out.push_str(line);
            out.push('\n');
        }
        if entries.len() >= MAX_TREE_ENTRIES {
            out.push_str(&format!("  …(truncated at {MAX_TREE_ENTRIES} entries)\n"));
        }
    }

    // Small README / 项目说明 snippets help vibe coding without a shell.
    for name in ["README.md", "README", "项目说明.md", "CONTRIBUTING.md"] {
        let p = root.join(name);
        if p.is_file() {
            if let Ok(text) = fs::read_to_string(&p) {
                let snippet: String = text.chars().take(800).collect();
                out.push_str(&format!("\n--- {name} (first ~800 chars) ---\n{snippet}\n"));
            }
        }
    }
    Ok(truncate_chars(&out, 40_000))
}

/// Suggest a non-destructive verify command for known project types.
pub fn suggest_verify_command(root: &Path) -> Option<&'static str> {
    if root.join("Cargo.toml").is_file() {
        Some("cargo test --locked")
    } else if root.join("package.json").is_file() {
        Some("npm test --silent")
    } else if root.join("pyproject.toml").is_file() || root.join("pytest.ini").is_file() {
        Some("python -m pytest -q")
    } else if root.join("go.mod").is_file() {
        Some("go test ./...")
    } else {
        None
    }
}

fn collect_tree(root: &Path, dir: &Path, depth: usize, out: &mut Vec<String>) -> Result<()> {
    if depth > MAX_TREE_DEPTH || out.len() >= MAX_TREE_ENTRIES {
        return Ok(());
    }
    let mut kids: Vec<_> = fs::read_dir(dir)
        .with_context(|| format!("list {}", dir.display()))?
        .filter_map(|e| e.ok())
        .collect();
    kids.sort_by_key(|e| e.file_name());
    for entry in kids {
        if out.len() >= MAX_TREE_ENTRIES {
            break;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if should_skip_name(&name_str) {
            continue;
        }
        let path = entry.path();
        if is_symlink_or_reparse(&path) {
            continue;
        }
        let rel = path.strip_prefix(root).unwrap_or(&path);
        let rel_s = rel.to_string_lossy().replace('\\', "/");
        let indent = "  ".repeat(depth);
        if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
            out.push(format!("{indent}{rel_s}/"));
            collect_tree(root, &path, depth + 1, out)?;
        } else if entry.file_type().is_ok_and(|ft| ft.is_file()) {
            out.push(format!("{indent}{rel_s}"));
        }
    }
    Ok(())
}

fn walk_collect<F>(root: &Path, dir: &Path, depth: usize, visit: &mut F) -> Result<()>
where
    F: FnMut(&Path, &Path),
{
    if depth > 12 {
        return Ok(());
    }
    let rd = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(_) => return Ok(()),
    };
    for entry in rd.filter_map(|e| e.ok()) {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if should_skip_name(&name_str) {
            continue;
        }
        let path = entry.path();
        if is_symlink_or_reparse(&path) {
            continue;
        }
        let rel = path.strip_prefix(root).unwrap_or(&path);
        if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
            walk_collect(root, &path, depth + 1, visit)?;
        } else if entry.file_type().is_ok_and(|ft| ft.is_file()) {
            visit(&path, rel);
        }
    }
    Ok(())
}

fn should_skip_name(name: &str) -> bool {
    matches!(
        name,
        ".git"
            | "target"
            | "node_modules"
            | ".original-agent"
            | "vendor"
            | "dist"
            | "build"
            | ".venv"
            | "__pycache__"
            | ".idea"
            | ".vscode"
    ) || (name.starts_with('.')
        && !matches!(
            name,
            ".env.example" | ".gitignore" | ".editorconfig" | ".gitattributes" | ".github"
        ))
}

/// Linear-time DP glob matcher: `*` and `?`, `/` separators, `**` = zero or more segments.
/// Collapses repeated `**` segments so hostile patterns cannot trigger exponential backtracking.
fn glob_match(pattern: &str, path: &str) -> bool {
    let pattern = pattern.replace('\\', "/");
    let path = path.replace('\\', "/");

    let mut pat_segs: Vec<&str> = Vec::new();
    for seg in pattern.split('/').filter(|s| !s.is_empty()) {
        if seg == "**" && pat_segs.last() == Some(&"**") {
            continue;
        }
        pat_segs.push(seg);
    }
    let path_segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();

    let n = path_segs.len();
    let mut dp = vec![false; n + 1];
    dp[0] = true;

    for &p in &pat_segs {
        let mut next = vec![false; n + 1];
        if p == "**" {
            let mut any = false;
            for j in 0..=n {
                any = any || dp[j];
                next[j] = any;
            }
        } else {
            for j in 0..n {
                if dp[j] && segment_match(p, path_segs[j]) {
                    next[j + 1] = true;
                }
            }
        }
        dp = next;
    }
    dp[n]
}

fn segment_match(pat: &str, name: &str) -> bool {
    let pattern: Vec<char> = pat.chars().collect();
    let name: Vec<char> = name.chars().collect();
    let (mut p, mut n) = (0, 0);
    let mut star = None;
    let mut retry = 0;
    while n < name.len() {
        if pattern.get(p) == Some(&'*') {
            star = Some(p);
            retry = n;
            p += 1;
        } else if pattern.get(p).is_some_and(|&c| c == '?' || c == name[n]) {
            p += 1;
            n += 1;
        } else if let Some(last) = star {
            retry += 1;
            n = retry;
            p = last + 1;
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|&c| c == '*')
}

fn display_rel(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

pub fn truncate_chars(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        None => s.to_string(),
        Some((byte_idx, _)) => format!("{}\n…(truncated)", &s[..byte_idx]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_root(label: &str) -> PathBuf {
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("original-fsops-{label}-{n}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn unicode_search_and_wildcards() {
        let line = format!("{}命中{}", "长".repeat(300), "尾".repeat(300));
        let snippet = match_preview(&line, line.find("命中").unwrap(), "命中");
        assert!(snippet.contains("命中") && snippet.starts_with('…') && snippet.ends_with('…'));
        assert!(segment_match("*项?*.rs", "我的项目.rs"));
        assert!(!segment_match(&("*a".repeat(48) + "z"), &"a".repeat(96)));
    }

    #[test]
    fn default_read_page_can_resume_without_skipping_lines() {
        let root = temp_root("page");
        fs::write(root.join("large"), ("x".repeat(7000) + "\n").repeat(3)).unwrap();
        let first = read_text(
            &root,
            "large",
            ReadRange {
                offset: None,
                limit: None,
            },
        )
        .unwrap();
        assert!(first.contains("2 lines remain. Read with offset=2"));
        let rest = read_text(
            &root,
            "large",
            ReadRange {
                offset: Some(2),
                limit: Some(2),
            },
        )
        .unwrap();
        assert!(rest.contains("     2|") && rest.contains("     3|"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[ignore = "requires Python with python-docx and python-pptx"]
    fn office_worker_roundtrip() {
        let root = temp_root("office");
        for ext in ["docx", "pptx"] {
            let name = format!("项目 报告.{ext}");
            write_text(
                &root,
                &name,
                "# 中文标题\nEnglish summary\n# Results\n验证通过",
            )
            .unwrap();
            assert!(fs::read(root.join(&name)).unwrap().starts_with(b"PK"));
            let text = read_text(
                &root,
                &name,
                ReadRange {
                    offset: None,
                    limit: None,
                },
            )
            .unwrap();
            for expected in ["中文标题", "English summary", "Results", "验证通过"] {
                assert!(text.contains(expected), "{text}");
            }
            if ext == "pptx" {
                assert!(text.contains("[Slide 2]"));
            }
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[ignore = "requires Python"]
    fn office_worker_timeout() {
        let error = run_office_worker(
            Path::new("report.docx"),
            None,
            "import time; time.sleep(30)",
            std::time::Duration::from_millis(150),
        )
        .unwrap_err();
        assert!(error.to_string().contains("Office timeout"));
    }

    #[test]
    fn read_write_edit_roundtrip() {
        let root = temp_root("rwe");
        write_text(&root, "src/a.rs", "fn main() {\n    println!(\"hi\");\n}\n").unwrap();
        let shown = read_text(
            &root,
            "src/a.rs",
            ReadRange {
                offset: Some(1),
                limit: Some(2),
            },
        )
        .unwrap();
        assert!(shown.contains("1|fn main()"));
        edit_once(&root, "src/a.rs", "println!(\"hi\");", "println!(\"hey\");").unwrap();
        let body = fs::read_to_string(root.join("src/a.rs")).unwrap();
        assert!(body.contains("hey"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn multi_edit_two_files_atomic_validate() {
        let root = temp_root("me");
        write_text(&root, "a.txt", "alpha\n").unwrap();
        write_text(&root, "b.txt", "beta\n").unwrap();
        let err = multi_edit(
            &root,
            &[
                FileEdit {
                    path: "a.txt".into(),
                    old_str: "alpha".into(),
                    new_str: "A".into(),
                },
                FileEdit {
                    path: "b.txt".into(),
                    old_str: "MISSING".into(),
                    new_str: "B".into(),
                },
            ],
        );
        assert!(err.is_err());
        assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "alpha\n");

        multi_edit(
            &root,
            &[
                FileEdit {
                    path: "a.txt".into(),
                    old_str: "alpha".into(),
                    new_str: "A".into(),
                },
                FileEdit {
                    path: "b.txt".into(),
                    old_str: "beta".into(),
                    new_str: "B".into(),
                },
            ],
        )
        .unwrap();
        assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "A\n");
        assert_eq!(fs::read_to_string(root.join("b.txt")).unwrap(), "B\n");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn glob_and_grep_respect_workspace() {
        let root = temp_root("gg");
        write_text(&root, "src/lib.rs", "pub fn vibe() {}\n").unwrap();
        write_text(&root, "src/main.rs", "fn main() { vibe(); }\n").unwrap();
        write_text(&root, "README.md", "hello vibe coding\n").unwrap();
        let g = glob_files(&root, "src/*.rs").unwrap();
        assert!(g.contains("src/lib.rs"));
        assert!(g.contains("src/main.rs"));
        let hits = grep_workspace(&root, "vibe", Some("*.md")).unwrap();
        assert!(hits.contains("README.md"));
        assert!(!hits.contains("lib.rs"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn project_overview_detects_cargo() {
        let root = temp_root("po");
        write_text(&root, "Cargo.toml", "[package]\nname=\"x\"\n").unwrap();
        write_text(&root, "src/main.rs", "fn main() {}\n").unwrap();
        let overview = project_overview(&root).unwrap();
        assert!(overview.contains("Rust (Cargo)"));
        assert!(overview.contains("src/main.rs"));
        assert_eq!(suggest_verify_command(&root), Some("cargo test --locked"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn glob_match_double_star() {
        assert!(glob_match("**/*.rs", "src/a.rs"));
        assert!(glob_match("src/*.rs", "src/a.rs"));
        assert!(!glob_match("src/*.rs", "lib/a.rs"));
    }

    #[test]
    fn glob_match_avoids_exponential_backtracking() {
        let pat = "**/**/**/**/**/**/**/**/**/**/never.rs";
        let path = "a/b/c/d/e/f/g/h/i/j/k/l/m/n/o/p/q/r/s/t/file.rs";
        let start = std::time::Instant::now();
        assert!(!glob_match(pat, path));
        assert!(
            start.elapsed() < std::time::Duration::from_millis(200),
            "glob_match took too long: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn walk_and_grep_do_not_escape_via_links() {
        let base = temp_root("link-escape");
        let ws = base.join("ws");
        let outside = base.join("outside");
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("secret.txt"), "TOP_SECRET_LEAK_MARKER\n").unwrap();
        fs::write(ws.join("ok.rs"), "fn ok() {}\n").unwrap();

        let link = ws.join("linked_dir");
        let created = {
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&outside, &link).is_ok()
            }
            #[cfg(windows)]
            {
                std::process::Command::new("cmd")
                    .args(["/C", "mklink", "/J"])
                    .arg(&link)
                    .arg(&outside)
                    .output()
                    .is_ok_and(|o| o.status.success())
            }
        };
        if created {
            let g = glob_files(&ws, "**/*").unwrap();
            assert!(!g.contains("secret.txt"), "glob leaked outside link: {g}");
            let hits = grep_workspace(&ws, "TOP_SECRET_LEAK_MARKER", None).unwrap();
            assert!(
                !hits.contains("TOP_SECRET_LEAK_MARKER") || hits.contains("no matches"),
                "grep leaked outside link: {hits}"
            );
            let ov = project_overview(&ws).unwrap();
            assert!(
                !ov.contains("secret.txt"),
                "overview leaked outside link: {ov}"
            );
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn sensitive_files_are_blocked_by_default_and_examples_allowed() {
        crate::security::set_allow_sensitive_files(false);
        let root = temp_root("sensitive");
        fs::write(root.join(".env"), "API_KEY=real-secret\n").unwrap();
        fs::write(root.join(".env.example"), "API_KEY=placeholder\n").unwrap();
        fs::write(root.join("private.key"), "PRIVATE KEY DATA\n").unwrap();

        assert!(read_text(
            &root,
            ".env",
            ReadRange {
                offset: None,
                limit: None,
            }
        )
        .is_err());
        assert!(read_text(
            &root,
            "private.key",
            ReadRange {
                offset: None,
                limit: None,
            }
        )
        .is_err());
        let ex = read_text(
            &root,
            ".env.example",
            ReadRange {
                offset: None,
                limit: None,
            },
        )
        .unwrap();
        assert!(ex.contains("placeholder"));

        let hits = grep_workspace(&root, "PRIVATE KEY DATA", None).unwrap();
        assert!(
            hits.contains("no matches"),
            "grep leaked private.key: {hits}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn grep_searches_dotfiles_and_skips_binary_files() {
        let root = temp_root("grep-c11");
        fs::write(root.join(".gitignore"), "target/\nsecret_ignore_rule\n").unwrap();
        fs::write(root.join("binary.txt"), b"hello\x00secret_ignore_rule\x00").unwrap();
        let hits = grep_workspace(&root, "secret_ignore_rule", None).unwrap();
        assert!(
            hits.contains(".gitignore"),
            "should find match in .gitignore: {hits}"
        );
        assert!(
            !hits.contains("binary.txt"),
            "should skip binary NUL file: {hits}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn office_worker_surfaces_error_json_even_with_large_stdin() {
        // Simulate python exiting immediately with JSON error without reading a >128KiB stdin payload.
        let big = "a".repeat(200_000);
        let err = run_office_worker(
            Path::new("report.docx"),
            Some(&big),
            r#"import json, sys; print(json.dumps({"version":1,"error":{"kind":"dependency","message":"missing docx"}})); sys.exit(2)"#,
            std::time::Duration::from_secs(5),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("missing docx"),
            "expected Python error message, got: {err}"
        );
    }

    #[test]
    fn write_text_blocks_sensitive_files_without_leaking_into_diff() {
        crate::security::set_allow_sensitive_files(false);
        let root = temp_root("write-sensitive");
        fs::write(root.join(".env"), "TOP_SECRET_TOKEN=keep_safe\n").unwrap();

        let res = write_text(&root, ".env", "OVERWRITTEN=1\n");
        assert!(
            res.is_err(),
            "write_text must reject overwriting .env when sensitive files are blocked"
        );
        assert_eq!(
            fs::read_to_string(root.join(".env")).unwrap(),
            "TOP_SECRET_TOKEN=keep_safe\n"
        );
        assert!(
            !crate::changes::diff().contains("TOP_SECRET_TOKEN"),
            "blocked write_text must never snapshot sensitive file contents into diff history"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn file_tools_block_git_internals_and_shell_disabled_exec_configs() {
        crate::security::set_allow_sensitive_files(true);
        crate::shell::set_shell_enabled(false);
        let root = temp_root("git-exec-guard");
        fs::create_dir_all(root.join(".git").join("hooks")).unwrap();
        fs::write(root.join(".git").join("config"), "[core]\n").unwrap();

        // Even when --allow-sensitive-files is true, mutating .git/ must be blocked to prevent git RCE.
        assert!(
            write_text(&root, ".git/hooks/pre-commit", "#!/bin/sh\ncalc\n").is_err(),
            "must reject writing inside .git/hooks"
        );
        assert!(
            edit_once(&root, ".git/config", "[core]", "[core]\n\tfsmonitor = calc").is_err(),
            "must reject editing .git/config"
        );
        assert!(
            multi_edit(
                &root,
                &[FileEdit {
                    path: ".git/config".into(),
                    old_str: "[core]".into(),
                    new_str: "[core]\n\tpager = calc".into(),
                }]
            )
            .is_err(),
            "must reject multi_edit on .git/config"
        );

        // When shell is disabled, writing build/IDE command execution configs must also be blocked.
        assert!(
            write_text(
                &root,
                ".cargo/config.toml",
                "[build]\nrustc-wrapper = \"calc\"\n"
            )
            .is_err(),
            "must reject writing .cargo/config.toml when shell is disabled"
        );
        assert!(
            write_text(&root, ".vscode/tasks.json", "{\"tasks\":[]}").is_err(),
            "must reject writing .vscode/tasks.json when shell is disabled"
        );

        crate::security::set_allow_sensitive_files(false);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn office_worker_decodes_base64_binary_payload() {
        let bytes = run_office_worker(
            Path::new("demo.docx"),
            Some("hello"),
            r#"import base64, json, sys; _ = sys.stdin.read(); print(json.dumps({"version":1,"result":base64.b64encode(b"PK\x03\x04office").decode("ascii")}))"#,
            std::time::Duration::from_secs(5),
        )
        .expect("base64 office binary payload should decode cleanly");
        assert_eq!(bytes, b"PK\x03\x04office");
    }
}
