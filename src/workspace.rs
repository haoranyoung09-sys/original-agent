//! Workspace path helpers: keep tool I/O inside the agent root.

use std::path::{Component, Path, PathBuf};

use anyhow::{bail, Context, Result};

/// Resolve `user_path` against `root`, forbidding `..` escape, dangling symlinks,
/// and absolute or drive-relative paths outside root.
pub fn resolve_in_workspace(root: &Path, user_path: &str) -> Result<PathBuf> {
    let trimmed = user_path.trim();
    if trimmed.is_empty() {
        bail!("路径不能为空");
    }
    if user_path.contains('\0') {
        bail!("路径不能包含空字符 (NUL)");
    }

    let user = Path::new(user_path);
    if user.components().any(|c| matches!(c, Component::ParentDir)) {
        bail!("路径禁止包含 '..'（不允许逃逸工作区）: {user_path}");
    }

    // Reject Windows drive-relative (`C:foo`) or root-relative (`\foo`) paths that are
    // not truly absolute yet hijack `Path::join`.
    if !user.is_absolute()
        && user
            .components()
            .any(|c| matches!(c, Component::Prefix(_) | Component::RootDir))
    {
        bail!("路径不允许使用驱动器相对或根相对格式: {user_path}");
    }

    let joined = if user.is_absolute() {
        user.to_path_buf()
    } else {
        root.join(user)
    };

    // Walk up using `symlink_metadata` (never `exists()`) so dangling symlinks or
    // NTFS junctions are NEVER skipped over and written through outside the workspace.
    let mut ancestor = joined.as_path();
    let mut missing = Vec::new();
    while std::fs::symlink_metadata(ancestor).is_err() {
        missing.push(ancestor.file_name().context("Invalid path")?.to_os_string());
        ancestor = ancestor.parent().context("No existing ancestor")?;
    }
    let mut resolved = std::fs::canonicalize(ancestor).with_context(|| {
        format!(
            "无法规范化路径（可能是悬空符号链接）: {}",
            ancestor.display()
        )
    })?;
    for part in missing.into_iter().rev() {
        resolved.push(part);
    }

    let root_canon = std::fs::canonicalize(root)
        .with_context(|| format!("无法规范化工作区根: {}", root.display()))?;

    if !resolved.starts_with(&root_canon) {
        bail!(
            "路径超出工作区: {} (工作区: {})",
            resolved.display(),
            root_canon.display()
        );
    }

    Ok(resolved)
}

/// Walk up from `start` to find the nearest ancestor containing `.git`, or return `start`.
pub fn discover_git_root(start: &Path) -> PathBuf {
    let canon = std::fs::canonicalize(start).unwrap_or_else(|_| start.to_path_buf());
    for ancestor in canon.ancestors() {
        if ancestor.join(".git").exists() {
            return ancestor.to_path_buf();
        }
    }
    canon
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn rejects_parent_dir() {
        let root = std::env::temp_dir();
        assert!(resolve_in_workspace(&root, "../etc/passwd").is_err());
    }

    #[test]
    fn resolution_has_no_side_effects() {
        let root = std::env::temp_dir();
        let name = format!("original-no-create-{}/nested/file", std::process::id());
        assert!(resolve_in_workspace(&root, &name).is_ok());
        assert!(!root.join(name).parent().unwrap().exists());
    }

    #[test]
    fn accepts_relative() {
        let dir = std::env::temp_dir().join(format!("pi-ds-ws-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let p = resolve_in_workspace(&dir, "a.txt").expect("ok");
        assert!(p.starts_with(std::fs::canonicalize(&dir).unwrap()));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn discovers_nearest_git_root() {
        let base = std::env::temp_dir().join(format!("orig-git-root-{}", std::process::id()));
        let nested = base.join("a").join("b");
        let _ = fs::create_dir_all(base.join(".git"));
        let _ = fs::create_dir_all(&nested);
        let found = discover_git_root(&nested);
        assert_eq!(found, std::fs::canonicalize(&base).unwrap());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn rejects_empty_path_and_dangling_reparse_escape() {
        let base = std::env::temp_dir().join(format!(
            "orig-ws-escape-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let ws = base.join("ws");
        let outside = base.join("outside_missing");
        fs::create_dir_all(&ws).unwrap();

        assert!(resolve_in_workspace(&ws, "").is_err());
        assert!(resolve_in_workspace(&ws, "   ").is_err());

        // Create a dangling link/junction pointing outside workspace.
        let link = ws.join("escape_link");
        let created = {
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&outside, &link).is_ok()
            }
            #[cfg(windows)]
            {
                // Directory junctions work without admin privileges on Windows.
                std::process::Command::new("cmd")
                    .args(["/C", "mklink", "/J"])
                    .arg(&link)
                    .arg(&outside)
                    .output()
                    .is_ok_and(|o| o.status.success())
            }
        };
        if created {
            assert!(
                resolve_in_workspace(&ws, "escape_link").is_err(),
                "dangling link pointing outside workspace must be rejected"
            );
            assert!(
                resolve_in_workspace(&ws, "escape_link/pwn.txt").is_err(),
                "child under dangling link pointing outside workspace must be rejected"
            );
        }
        let _ = fs::remove_dir_all(&base);
    }
}
