//! Shared tool-name dispatch used by Anthropic wrappers and the OpenAI loop.

use std::path::Path;

use serde_json::Value;

use crate::fsops::{
    edit_once, glob_files, grep_workspace, multi_edit, project_overview, read_text,
    suggest_verify_command, truncate_chars, write_text, FileEdit, ReadRange,
};
use crate::shell::{execute_shell, shell_enabled};

#[derive(Debug, Clone)]
pub struct ToolSpec {
    pub name: &'static str,
    pub description: &'static str,
    pub parameters: Value,
}

pub fn tool_specs() -> Vec<ToolSpec> {
    let shell_desc = if cfg!(windows) {
        "Run a shell command in the workspace via PowerShell (-Command). Requires --allow-shell."
    } else {
        "Run a shell command in the workspace via /bin/sh -c. Requires --allow-shell."
    };
    vec![
        ToolSpec {
            name: "project_overview",
            description: "Summarize project type, shallow tree, and README snippet for orientation.",
            parameters: serde_json::json!({ "type": "object", "properties": {} }),
        },
        ToolSpec {
            name: "glob",
            description: "List workspace files matching a glob (* ? **/). No shell required.",
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "Glob relative to workspace, e.g. src/**/*.rs" }
                },
                "required": ["pattern"]
            }),
        },
        ToolSpec {
            name: "grep",
            description: "Search workspace file contents (literal). Optional glob filter. No shell.",
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Literal substring to find" },
                    "glob": { "type": "string", "description": "Optional file glob filter" }
                },
                "required": ["query"]
            }),
        },
        ToolSpec {
            name: "read",
            description: "Read a text file from the workspace (1-based offset/limit). Prefer before editing.",
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path relative to workspace root" },
                    "offset": { "type": "integer", "description": "1-based start line (optional)" },
                    "limit": { "type": "integer", "description": "Max lines to return (optional)" }
                },
                "required": ["path"]
            }),
        },
        ToolSpec {
            name: "write",
            description: "Create or overwrite a text file in the workspace.",
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path relative to workspace root" },
                    "content": { "type": "string", "description": "Full file contents to write" }
                },
                "required": ["path", "content"]
            }),
        },
        ToolSpec {
            name: "edit",
            description: "Replace a unique exact string in a workspace file (str_replace).",
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path relative to workspace root" },
                    "old_str": { "type": "string", "description": "Exact text to find (must be unique)" },
                    "new_str": { "type": "string", "description": "Replacement text" }
                },
                "required": ["path", "old_str", "new_str"]
            }),
        },
        ToolSpec {
            name: "multi_edit",
            description: "Apply multiple unique str_replace edits across one or more workspace files in one batch. Validates all edits before writing.",
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "edits": {
                        "type": "array",
                        "description": "Ordered unique str_replace edits; all validated before any write",
                        "items": {
                            "type": "object",
                            "properties": {
                                "path": { "type": "string" },
                                "old_str": { "type": "string" },
                                "new_str": { "type": "string" }
                            },
                            "required": ["path", "old_str", "new_str"]
                        }
                    }
                },
                "required": ["edits"]
            }),
        },
        ToolSpec {
            name: "verify",
            description: "Run build/test feedback after edits. Requires --allow-shell; without it returns a suggested command.",
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "Optional override; default auto-detects cargo/npm/pytest/go" },
                    "timeout_secs": { "type": "integer", "description": "Timeout seconds (default 180, max 600)" }
                }
            }),
        },
        ToolSpec {
            name: "bash",
            description: shell_desc,
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "Shell command to execute" },
                    "timeout_secs": { "type": "integer", "description": "Timeout seconds (default 60, max 600)" }
                },
                "required": ["command"]
            }),
        },
    ]
}

pub fn openai_tool_defs() -> Value {
    Value::Array(
        tool_specs()
            .into_iter()
            .map(|spec| {
                serde_json::json!({
                    "type": "function",
                    "function": {
                        "name": spec.name,
                        "description": spec.description,
                        "parameters": spec.parameters,
                    }
                })
            })
            .collect(),
    )
}

pub fn dispatch(name: &str, args: &Value, root: &Path) -> String {
    dispatch_with_status(name, args, root).0
}

pub fn dispatch_with_status(name: &str, args: &Value, root: &Path) -> (String, bool) {
    if !args.is_object() {
        return ("invalid tool input: expected an object".into(), false);
    }
    let required: &[&str] = match name {
        "read" => &["path"],
        "write" => &["path", "content"],
        "edit" => &["path", "old_str", "new_str"],
        "glob" => &["pattern"],
        "grep" => &["query"],
        "bash" => &["command"],
        _ => &[],
    };
    for key in required {
        if args.get(*key).and_then(Value::as_str).is_none() {
            return (
                format!("invalid {name} input: {key} must be a string"),
                false,
            );
        }
    }
    if name == "read" {
        for key in ["offset", "limit"] {
            if let Some(value) = args.get(key) {
                if value
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .is_none()
                {
                    return (
                        format!("invalid read input: {key} must be a nonnegative integer"),
                        false,
                    );
                }
            }
        }
    }
    let (raw_out, ok) = match name {
        "read" => {
            let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let offset = args
                .get("offset")
                .and_then(|v| v.as_u64())
                .map(|n| n as usize);
            let limit = args
                .get("limit")
                .and_then(|v| v.as_u64())
                .map(|n| n as usize);
            match read_text(root, path, ReadRange { offset, limit }) {
                Ok(s) => (s, true),
                Err(e) => (e.to_string(), false),
            }
        }
        "write" => {
            let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let content = args.get("content").and_then(|v| v.as_str()).unwrap_or("");
            match write_text(root, path, content) {
                Ok(s) => (s, true),
                Err(e) => (e.to_string(), false),
            }
        }
        "edit" => {
            let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let old = args.get("old_str").and_then(|v| v.as_str()).unwrap_or("");
            let new = args.get("new_str").and_then(|v| v.as_str()).unwrap_or("");
            match edit_once(root, path, old, new) {
                Ok(s) => (s, true),
                Err(e) => (e.to_string(), false),
            }
        }
        "multi_edit" => {
            let Some(arr) = args.get("edits").and_then(|v| v.as_array()) else {
                return (
                    "invalid multi_edit input: edits array required".into(),
                    false,
                );
            };
            let mut edits = Vec::new();
            for (i, item) in arr.iter().enumerate() {
                for key in ["path", "old_str", "new_str"] {
                    if item.get(key).and_then(Value::as_str).is_none() {
                        return (
                            format!("invalid multi_edit edits[{i}]: {key} must be a string"),
                            false,
                        );
                    }
                }
                let path = item
                    .get("path")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let old_str = item
                    .get("old_str")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let new_str = item
                    .get("new_str")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if path.is_empty() {
                    return (
                        format!("invalid multi_edit edits[{i}]: path required"),
                        false,
                    );
                }
                edits.push(FileEdit {
                    path,
                    old_str,
                    new_str,
                });
            }
            match multi_edit(root, &edits) {
                Ok(s) => (s, true),
                Err(e) => (e.to_string(), false),
            }
        }
        "glob" => {
            let pattern = args.get("pattern").and_then(|v| v.as_str()).unwrap_or("");
            match glob_files(root, pattern) {
                Ok(s) => (s, true),
                Err(e) => (e.to_string(), false),
            }
        }
        "grep" => {
            let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            let glob = args.get("glob").and_then(|v| v.as_str());
            match grep_workspace(root, query, glob) {
                Ok(s) => (s, true),
                Err(e) => (e.to_string(), false),
            }
        }
        "project_overview" => match project_overview(root) {
            Ok(s) => (s, true),
            Err(e) => (e.to_string(), false),
        },
        "verify" => {
            let command = args.get("command").and_then(|v| v.as_str());
            let timeout = args
                .get("timeout_secs")
                .and_then(|v| v.as_u64())
                .unwrap_or(180)
                .clamp(1, 600);
            let body = run_verify(root, command, timeout);
            let ok = body.lines().any(|line| line == "exit_code: 0");
            (body, ok)
        }
        "bash" => {
            let command = args.get("command").and_then(|v| v.as_str()).unwrap_or("");
            let timeout = args
                .get("timeout_secs")
                .and_then(|v| v.as_u64())
                .unwrap_or(60)
                .clamp(1, 600);
            if command.trim().is_empty() {
                return ("command must not be empty".into(), false);
            }
            let result = execute_shell(command, &root.to_path_buf(), timeout);
            let ok = result.0 == 0;
            (format_shell_result(result), ok)
        }
        other => (format!("unknown tool: {other}"), false),
    };
    (crate::security::redact_outbound_tool_output(&raw_out), ok)
}

pub fn run_verify(root: &Path, command: Option<&str>, timeout_secs: u64) -> String {
    if !shell_enabled() {
        let suggested = suggest_verify_command(root).unwrap_or("cargo test / npm test / …");
        return format!(
            "verify blocked: shell disabled. Restart with --allow-shell to run tests/builds.\nSuggested: {suggested}"
        );
    }
    let cmd = match command.map(str::trim).filter(|s| !s.is_empty()) {
        Some(c) => c.to_string(),
        None => match suggest_verify_command(root) {
            Some(c) => c.to_string(),
            None => {
                return "No auto verify command detected for this workspace; pass `command` explicitly."
                    .into()
            }
        },
    };
    let mut body = format!("verify command: {cmd}\n");
    body.push_str(&format_shell_result(execute_shell(
        &cmd,
        &root.to_path_buf(),
        timeout_secs,
    )));
    body
}

fn format_shell_result(result: (i32, String, String)) -> String {
    let (code, stdout, stderr) = result;
    let mut body = format!("exit_code: {code}\n");
    if !stdout.is_empty() {
        body.push_str("stdout:\n");
        body.push_str(&truncate_chars(&stdout, 60_000));
        body.push('\n');
    }
    if !stderr.is_empty() {
        body.push_str("stderr:\n");
        body.push_str(&truncate_chars(&stderr, 20_000));
        body.push('\n');
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::set_shell_enabled;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_root() -> std::path::PathBuf {
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("original-dispatch-{n}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname=\"demo\"\nversion=\"0.1.0\"\nedition=\"2021\"\n",
        )
        .unwrap();
        fs::write(dir.join("src/lib.rs"), "pub fn x() -> i32 { 1 }\n").unwrap();
        dir
    }

    #[test]
    fn dispatch_read_and_multi_edit() {
        let root = temp_root();
        let read = dispatch("read", &serde_json::json!({"path":"src/lib.rs"}), &root);
        assert!(read.contains("pub fn x"));
        let edited = dispatch(
            "multi_edit",
            &serde_json::json!({
                "edits": [{"path":"src/lib.rs","old_str":"1","new_str":"2"}]
            }),
            &root,
        );
        assert!(edited.contains("replacement"));
        assert!(fs::read_to_string(root.join("src/lib.rs"))
            .unwrap()
            .contains("2"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn verify_blocked_without_shell() {
        set_shell_enabled(false);
        let root = temp_root();
        let msg = dispatch("verify", &serde_json::json!({}), &root);
        assert!(msg.contains("shell disabled"));
        assert!(msg.contains("cargo test"));
        let bash = dispatch("bash", &serde_json::json!({"command":"echo hi"}), &root);
        assert!(bash.contains("126") || bash.contains("Shell disabled"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn tool_defs_include_vibe_tools() {
        let defs = openai_tool_defs();
        let names: Vec<&str> = defs
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t.pointer("/function/name")?.as_str())
            .collect();
        for need in [
            "read",
            "write",
            "edit",
            "multi_edit",
            "glob",
            "grep",
            "project_overview",
            "verify",
            "bash",
        ] {
            assert!(names.contains(&need), "missing {need}");
        }
    }

    #[tokio::test]
    async fn openai_and_anthropic_tool_schemas_are_unified() {
        use claudius::Agent as _;
        let agent = crate::agent::OriginalAgent::new(
            std::env::temp_dir(),
            "claude-sonnet-4".into(),
            crate::session::EffortLevel::Medium,
            1024,
        )
        .unwrap();
        let anthropic_tools = agent.tools().await;
        let openai_defs = openai_tool_defs();
        let openai_arr = openai_defs.as_array().unwrap();
        assert_eq!(anthropic_tools.len(), openai_arr.len());

        for oai in openai_arr {
            let name = oai.pointer("/function/name").unwrap().as_str().unwrap();
            let oai_schema = oai.pointer("/function/parameters").unwrap();
            let oai_desc = oai
                .pointer("/function/description")
                .unwrap()
                .as_str()
                .unwrap();

            let anth = anthropic_tools
                .iter()
                .find(|t| t.name() == name)
                .unwrap_or_else(|| panic!("Anthropic missing tool {name}"));
            let anth_val = serde_json::to_value(anth.to_param()).unwrap();
            assert_eq!(
                &anth_val["input_schema"], oai_schema,
                "input schema diverged between Anthropic and OpenAI for tool `{name}`"
            );
            assert_eq!(
                anth_val["description"].as_str().unwrap(),
                oai_desc,
                "description diverged between Anthropic and OpenAI for tool `{name}`"
            );
        }
    }
}

#[cfg(test)]
mod argument_safety_tests {
    use super::*;
    #[test]
    fn malformed_mutations_preserve_file() {
        let root = std::env::temp_dir().join(format!("original-arg-safety-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("test.txt"), "keep").unwrap();
        for (name, args) in [
            ("write", serde_json::json!({"path":"test.txt"})),
            (
                "write",
                serde_json::json!({"path":"test.txt","content":null}),
            ),
            (
                "edit",
                serde_json::json!({"path":"test.txt","old_str":"keep"}),
            ),
            (
                "multi_edit",
                serde_json::json!({"edits":[{"path":"test.txt","old_str":"keep"}]}),
            ),
        ] {
            assert!(dispatch(name, &args, &root).starts_with("invalid"));
            assert_eq!(
                std::fs::read_to_string(root.join("test.txt")).unwrap(),
                "keep"
            );
        }
        assert!(dispatch(
            "write",
            &serde_json::json!({"path":"test.txt","content":""}),
            &root
        )
        .contains("wrote"));
        assert_eq!(std::fs::read_to_string(root.join("test.txt")).unwrap(), "");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn outbound_tool_results_redact_embedded_secrets_by_default() {
        crate::security::set_allow_sensitive_files(false);
        let root = std::env::temp_dir().join(format!(
            "original-outbound-redact-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("app.yaml"),
            "github_token: ghp_1234567890abcdefghijklmnop\ndb: postgres://admin:s3cr3tPass@db.local/app\n",
        )
        .unwrap();

        let read_out = dispatch("read", &serde_json::json!({"path": "app.yaml"}), &root);
        assert!(
            !read_out.contains("ghp_1234567890abcdefghijklmnop")
                && !read_out.contains("s3cr3tPass")
                && read_out.contains("[REDACTED]"),
            "read tool leaked secret to cloud LLM payload: {read_out}"
        );

        let grep_out = dispatch("grep", &serde_json::json!({"query": "github_token"}), &root);
        assert!(
            !grep_out.contains("ghp_1234567890abcdefghijklmnop") && grep_out.contains("[REDACTED]"),
            "grep tool leaked secret to cloud LLM payload: {grep_out}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
