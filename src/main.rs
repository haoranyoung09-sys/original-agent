//! original — multi-provider Pi-like terminal coding agent (claudius + OpenAI-compatible).

mod agent;
mod archive;
mod changes;
mod commands;
mod config;
mod fsops;
mod local_model;
mod login;
mod model_catalog;
mod openai_client;
mod provider;
mod repair;
mod security;
mod session;
mod shell;
mod subscription;
mod terminal;
mod tool_dispatch;
mod tool_display;
mod tools;
mod ui;
mod workspace;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use clap::Parser;
use claudius::{
    Agent, Anthropic, Budget, ContentBlock, MessageParam, MessageParamContent, MessageRole,
};
use rustyline::error::ReadlineError;
use rustyline::validate::ValidationResult;
use rustyline::{
    Cmd, ConditionalEventHandler, Editor, Event, EventContext, EventHandler, KeyCode, KeyEvent,
    Modifiers, RepeatCount,
};

use crate::agent::{AgentRuntime, OriginalAgent};
use crate::config::Config;
#[cfg(test)]
use crate::login::sanitize_pasted_secret;
use crate::login::{apply_model_pricing_and_context, choose, do_local_login, do_login};
use crate::openai_client::{ChatMessage, OpenAiClient};
use crate::provider::{ApiStyle, ProviderId};
#[cfg(test)]
use crate::repair::repair_excerpt;
use crate::repair::{repair_feedback, run_verification};
use crate::session::{SessionState, SharedSession};

enum Backend {
    Anthropic(Anthropic),
    OpenAi {
        client: OpenAiClient,
        _local_server: Option<local_model::LocalServerGuard>,
    },
}

impl Backend {
    fn base_url(&self) -> Option<&str> {
        match self {
            Self::OpenAi {
                _local_server: Some(guard),
                ..
            } => Some(guard.base_url.as_str()),
            _ => None,
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "original",
    about = "original — Pi-like multi-provider terminal coding agent",
    version
)]
struct Cli {
    /// Use the classic inline terminal interface.
    #[arg(long)]
    classic: bool,
    #[arg(long)]
    cwd: Option<PathBuf>,
    /// Open an official CLI; authentication and billing remain with that client.
    #[arg(long, value_enum, conflicts_with_all = ["print", "message", "allow_shell", "max_tokens", "budget_tokens"])]
    subscription: Option<subscription::Client>,
    /// Allow model-generated shell commands with your full user permissions.
    #[arg(long)]
    allow_shell: bool,
    /// Automatically run detected project verification after file-tool edits.
    #[arg(long)]
    auto_verify: bool,
    /// Do not write local session archives or command history.
    #[arg(long)]
    no_record: bool,
    /// Allow file tools to read/edit sensitive files (.env, private keys, credential files).
    #[arg(long)]
    allow_sensitive_files: bool,
    /// Maximum duration of each shell/verification command, in seconds.
    #[arg(long, default_value_t = 600, value_parser = clap::value_parser!(u64).range(1..=600))]
    command_timeout: u64,
    #[arg(long)]
    show_thinking: bool,
    /// Display tool calls and execution status.
    #[arg(long)]
    show_tools: bool,
    #[arg(short = 'p', long = "print")]
    print: Option<String>,
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    message: Vec<String>,
    #[arg(long)]
    max_tokens: Option<u32>,
    #[arg(long)]
    budget_tokens: Option<u32>,
}

fn load_dotenv() {
    // Only load explicit user configuration, never an untrusted workspace .env.
    if let Ok(dir) = Config::config_dir() {
        let alt = dir.join(".env");
        if alt.exists() {
            let _ = dotenvy::from_path(alt);
        }
    }
}

async fn build_backend(cfg: &Config) -> Result<Backend> {
    cfg.validate()?;
    if cfg.provider == ProviderId::Local {
        let path_str = cfg
            .local_model_path
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .context("未配置本地 GGUF 模型路径；请运行 /login 选择本地模型")?;
        let guard = local_model::start_llama_server(
            std::path::Path::new(path_str),
            &cfg.model,
            cfg.context_window,
        )
        .await?;
        let client = OpenAiClient::new(guard.api_key.clone(), &guard.base_url)?;
        return Ok(Backend::OpenAi {
            client,
            _local_server: Some(guard),
        });
    }
    let key = cfg.effective_api_key().context("缺少 API Key")?;
    anyhow::ensure!(
        !key.chars().any(char::is_control),
        "API Key 不能包含控制字符"
    );
    anyhow::ensure!(
        !key.to_ascii_lowercase().starts_with("file://"),
        "出于安全考虑，API Key 不能使用 file:// 路径"
    );
    match cfg.api_style {
        ApiStyle::Anthropic => {
            let client = Anthropic::new(Some(key))
                .context("创建 Anthropic 兼容客户端失败")?
                .with_timeout(std::time::Duration::from_secs(300))
                .context("配置 Anthropic HTTP 超时失败")?
                .with_base_url(provider::anthropic_base_url(&cfg.base_url));
            Ok(Backend::Anthropic(client))
        }
        ApiStyle::OpenAI => Ok(Backend::OpenAi {
            client: OpenAiClient::new(key, &cfg.base_url)?,
            _local_server: None,
        }),
    }
}

fn print_help() {
    ui::print_help_panel();
}

fn print_turn_delta(before_len: usize, messages: &[MessageParam]) {
    for msg in messages.iter().skip(before_len) {
        match msg.role {
            MessageRole::Assistant => match &msg.content {
                MessageParamContent::String(text) => ui::print_answer(text),
                MessageParamContent::Array(blocks) => {
                    for block in blocks {
                        match block {
                            ContentBlock::Text(t) => ui::print_answer(&t.text),
                            ContentBlock::Thinking(t) if tool_display::thinking_enabled() => {
                                ui::print_thought(&t.thinking)
                            }
                            _ => (),
                        }
                    }
                }
            },
            MessageRole::User => {
                if let MessageParamContent::Array(blocks) = &msg.content {
                    for block in blocks {
                        if let ContentBlock::ToolResult(tr) = block {
                            let preview = match &tr.content {
                                Some(claudius::ToolResultBlockContent::String(s)) => {
                                    let s = s.replace('\n', " ");
                                    if s.len() > 120 {
                                        format!("{}…", s.chars().take(120).collect::<String>())
                                    } else {
                                        s
                                    }
                                }
                                _ => String::from("(ok)"),
                            };
                            let mark = if tr.is_error.unwrap_or(false) {
                                "!"
                            } else {
                                "✓"
                            };
                            if tool_display::tools_enabled() {
                                println!(
                                    "  {mark} tool_result: {}",
                                    security::sanitize_terminal_text(&preview)
                                );
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

async fn run_anthropic_turn(
    agent: &mut OriginalAgent,
    client: &Anthropic,
    messages: &mut Vec<MessageParam>,
    budget_tokens: u32,
    user_text: &str,
    session: &SharedSession,
) -> Result<()> {
    archive::record("user", serde_json::json!(user_text));
    let before = messages.len();
    messages.push(MessageParam {
        role: MessageRole::User,
        content: MessageParamContent::String(user_text.to_string()),
    });

    // Fresh per-turn token budget so cumulative session usage never silently starves later turns.
    let per_turn_cap = (budget_tokens as u64).saturating_mul(20).max(4_000_000);
    let turn_budget = Arc::new(Budget::new_flat_rate(per_turn_cap * 1000, 1000));
    let mut renderer = agent::OriginalStreamRenderer::new();
    let stream_ctx = claudius::AgentStreamContext::root("");

    match agent
        .take_turn_streaming(client, messages, &turn_budget, &mut renderer, stream_ctx)
        .await
    {
        Ok(outcome) => {
            renderer.finish_all();
            if outcome.request_count == 0 {
                messages.truncate(before);
                anyhow::bail!("模型未发起请求（可能是单轮预算上限过低，请检查 --budget-tokens）");
            }
            if matches!(outcome.stop_reason, claudius::StopReason::MaxTokens) {
                eprintln!(
                    "提示：模型输出达到单轮上限（--max-tokens 或 --budget-tokens），部分回复可能未完成。"
                );
            } else if matches!(outcome.stop_reason, claudius::StopReason::Refusal) {
                eprintln!("提示：模型拒绝了本轮请求（stop_reason: refusal）。");
            }
            archive::record(
                "turn",
                serde_json::to_value(&messages[before..]).unwrap_or_default(),
            );
            if !renderer.printed_any() {
                print_turn_delta(before, messages);
            }
            if let Ok(mut s) = session.lock() {
                s.usage.record_turn(
                    outcome.usage.input_tokens,
                    outcome.usage.output_tokens,
                    outcome.usage.cache_read_input_tokens,
                    outcome.usage.cache_creation_input_tokens,
                );
            }
            Ok(())
        }
        Err(err) => {
            renderer.finish_all();
            messages.truncate(before);
            archive::record("error", serde_json::json!(err.to_string()));
            Err(anyhow::anyhow!("agent turn failed: {err}"))
        }
    }
}

async fn run_openai_turn(
    client: &OpenAiClient,
    model: &str,
    cwd: &std::path::Path,
    history: &mut Vec<ChatMessage>,
    user_text: &str,
    max_tokens: u32,
    session: &SharedSession,
) -> Result<()> {
    archive::record("user", serde_json::json!(user_text));
    let archive_before = history.len();
    let (context_window, effort) = session
        .lock()
        .map(|s| (s.context_window, s.effort))
        .unwrap_or((config::DEFAULT_CONTEXT_WINDOW, session::EffortLevel::Medium));
    let response = openai_client::take_turn(
        client,
        model,
        cwd,
        history,
        user_text,
        max_tokens,
        context_window,
        effort,
    )
    .await;
    if let Err(e) = &response {
        history.truncate(archive_before);
        archive::record("error", serde_json::json!(e.to_string()));
    }
    let usage = response?;
    archive::record(
        "turn",
        serde_json::to_value(&history[archive_before..]).unwrap_or_default(),
    );
    if let Ok(mut s) = session.lock() {
        s.usage.record_turn(
            usage.input_tokens,
            usage.output_tokens,
            usage.cache_read_tokens,
            usage.cache_creation_tokens,
        );
    }
    Ok(())
}

struct CycleEffortHandler {
    session: SharedSession,
    runtime: Arc<Mutex<AgentRuntime>>,
}

impl ConditionalEventHandler for CycleEffortHandler {
    fn handle(
        &self,
        _evt: &Event,
        _n: RepeatCount,
        _positive: bool,
        _ctx: &EventContext,
    ) -> Option<Cmd> {
        let (new_effort, snapshot) = {
            let mut s = self.session.lock().ok()?;
            s.effort = s.effort.cycle();
            (s.effort, s.clone())
        };
        if let Ok(mut rt) = self.runtime.lock() {
            rt.effort = new_effort;
        }
        if let Ok(mut cfg) = Config::load() {
            cfg.effort = new_effort;
            let _ = cfg.save();
            ui::emit_host_status(&snapshot, &cfg);
        } else {
            ui::emit_host_status(&snapshot, &Config::default());
        }
        Some(Cmd::Repaint)
    }
}

struct ToggleThinkingHandler {
    session: SharedSession,
}

impl ConditionalEventHandler for ToggleThinkingHandler {
    fn handle(
        &self,
        _evt: &Event,
        _n: RepeatCount,
        _positive: bool,
        _ctx: &EventContext,
    ) -> Option<Cmd> {
        let next = !tool_display::thinking_enabled();
        tool_display::SHOW_THINKING.store(next, std::sync::atomic::Ordering::Relaxed);
        if let Ok(s) = self.session.lock() {
            let cfg = Config::load().unwrap_or_default();
            ui::emit_host_status(&s, &cfg);
        }
        Some(Cmd::Repaint)
    }
}

struct ToggleShellHandler {
    session: SharedSession,
}

impl ConditionalEventHandler for ToggleShellHandler {
    fn handle(
        &self,
        _evt: &Event,
        _n: RepeatCount,
        _positive: bool,
        ctx: &EventContext,
    ) -> Option<Cmd> {
        if shell::raw_shell_enabled() {
            tools::set_shell_enabled(false);
            if let Ok(s) = self.session.lock() {
                let cfg = Config::load().unwrap_or_default();
                ui::emit_host_status(&s, &cfg);
            }
            return Some(Cmd::Repaint);
        }
        if ctx.line().trim().is_empty() {
            return Some(Cmd::Insert(1, "/shell on".into()));
        }
        Some(Cmd::Noop)
    }
}

struct OpenSettingsHandler;

impl ConditionalEventHandler for OpenSettingsHandler {
    fn handle(
        &self,
        _evt: &Event,
        _n: RepeatCount,
        _positive: bool,
        ctx: &EventContext,
    ) -> Option<Cmd> {
        if ctx.line().trim().is_empty() {
            return Some(Cmd::Insert(1, "/settings".into()));
        }
        Some(Cmd::Noop)
    }
}

struct BusyGuard;

impl BusyGuard {
    fn start() -> Self {
        ui::emit_host_busy(true);
        Self
    }
}

impl Drop for BusyGuard {
    fn drop(&mut self) {
        ui::emit_host_busy(false);
    }
}

#[derive(Clone)]
struct ReplHelper {
    input_frame: bool,
    session: SharedSession,
    cwd: PathBuf,
}

fn complete_workspace_paths(
    cwd: &std::path::Path,
    raw_prefix: &str,
) -> Vec<rustyline::completion::Pair> {
    let normalized = raw_prefix.replace('\\', "/");
    let (dir_part, file_prefix) = match normalized.rsplit_once('/') {
        Some((d, f)) => (d, f),
        None => ("", normalized.as_str()),
    };
    let search_dir = if dir_part.is_empty() {
        cwd.to_path_buf()
    } else {
        if dir_part.split('/').any(|seg| seg == "..") {
            return Vec::new();
        }
        cwd.join(dir_part)
    };
    let Ok(rd) = std::fs::read_dir(&search_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name == ".git" || name == "target" || name == "node_modules" {
            continue;
        }
        if !name.starts_with(file_prefix) {
            continue;
        }
        let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
        let mut rel = if dir_part.is_empty() {
            name.clone()
        } else {
            format!("{dir_part}/{name}")
        };
        if is_dir {
            rel.push('/');
        }
        out.push(rustyline::completion::Pair {
            display: format!("@{rel}"),
            replacement: format!("@{rel}"),
        });
        if out.len() >= 32 {
            break;
        }
    }
    out.sort_by(|a, b| a.replacement.cmp(&b.replacement));
    out
}

fn strip_line_continuations(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for line in input.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if let Some(stripped) = line.strip_suffix('\\') {
            let backslashes = line.bytes().rev().take_while(|&b| b == b'\\').count();
            if backslashes % 2 == 1 {
                out.push_str(stripped);
                out.push('\n');
                continue;
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    if !input.ends_with('\n') {
        out.pop();
    }
    out
}

impl rustyline::Helper for ReplHelper {}
impl rustyline::completion::Completer for ReplHelper {
    type Candidate = rustyline::completion::Pair;

    fn complete(
        &self,
        line: &str,
        pos: usize,
        _ctx: &rustyline::Context<'_>,
    ) -> rustyline::Result<(usize, Vec<Self::Candidate>)> {
        let prefix = &line[..pos];
        if let Some(at_idx) = prefix.rfind('@') {
            let prev_ok = at_idx == 0
                || prefix[..at_idx]
                    .chars()
                    .last()
                    .is_some_and(char::is_whitespace);
            let token = &prefix[at_idx + 1..];
            if prev_ok && !token.contains(char::is_whitespace) {
                return Ok((at_idx, complete_workspace_paths(&self.cwd, token)));
            }
        }
        if !prefix.starts_with('/') {
            return Ok((0, Vec::new()));
        }
        if let Some((cmd, rest)) = prefix.split_once(char::is_whitespace) {
            let arg_start = prefix.len() - rest.trim_start().len();
            let arg_prefix = &prefix[arg_start..];
            let options: Vec<String> = match cmd {
                "/theme" => vec!["none", "dark", "light"]
                    .into_iter()
                    .map(String::from)
                    .collect(),
                "/thinking" | "/shell" | "/tools" => {
                    vec!["on", "off"].into_iter().map(String::from).collect()
                }
                "/undo" => vec!["all".into()],
                "/privacy" => vec!["purge".into()],
                "/history" => vec!["clear".into(), "delete".into()],
                "/model" => self
                    .session
                    .lock()
                    .map(|s| {
                        model_catalog::suggested_models(s.provider)
                            .iter()
                            .map(|m| (*m).to_string())
                            .collect()
                    })
                    .unwrap_or_default(),
                _ => Vec::new(),
            };
            let matches = options
                .into_iter()
                .filter(|opt| opt.starts_with(arg_prefix))
                .map(|opt| rustyline::completion::Pair {
                    display: opt.clone(),
                    replacement: opt,
                })
                .collect();
            return Ok((arg_start, matches));
        }
        let matches = commands::SLASH_COMMANDS
            .iter()
            .filter(|cmd| cmd.starts_with(prefix))
            .map(|cmd| rustyline::completion::Pair {
                display: (*cmd).to_string(),
                replacement: (*cmd).to_string(),
            })
            .collect();
        Ok((0, matches))
    }
}
impl rustyline::hint::Hinter for ReplHelper {
    type Hint = String;
    fn hint(&self, line: &str, pos: usize, _ctx: &rustyline::Context<'_>) -> Option<String> {
        if pos != line.len() || !line.starts_with('/') || line.contains(char::is_whitespace) {
            return None;
        }
        commands::SLASH_COMMANDS
            .iter()
            .find(|cmd| cmd.starts_with(line) && **cmd != line)
            .map(|cmd| cmd[line.len()..].to_string())
    }
}
impl rustyline::highlight::Highlighter for ReplHelper {
    fn highlight_prompt<'b, 's: 'b, 'p: 'b>(
        &'s self,
        prompt: &'p str,
        _default: bool,
    ) -> std::borrow::Cow<'b, str> {
        if self.input_frame {
            let effort = self
                .session
                .lock()
                .map(|s| s.effort)
                .unwrap_or(session::EffortLevel::Medium);
            return std::borrow::Cow::Owned(ui::color_prompt_for_effort(prompt, effort));
        }
        std::borrow::Cow::Borrowed(prompt)
    }

    fn highlight_hint<'h>(&self, hint: &'h str) -> std::borrow::Cow<'h, str> {
        if ui::color_enabled() {
            // Use explicit 256-color muted gray instead of SGR 2 (dim), which vt100 ignores.
            std::borrow::Cow::Owned(format!("\x1b[38;5;240m{hint}\x1b[0m"))
        } else {
            std::borrow::Cow::Borrowed(hint)
        }
    }
}
impl rustyline::validate::Validator for ReplHelper {
    fn validate(
        &self,
        ctx: &mut rustyline::validate::ValidationContext,
    ) -> rustyline::Result<ValidationResult> {
        let input = ctx.input();
        if !input.trim_start().starts_with('/') {
            let trimmed = input.trim_end_matches(&['\r', '\n'][..]);
            if trimmed.ends_with('\\') {
                let backslashes = trimmed.bytes().rev().take_while(|&b| b == b'\\').count();
                if backslashes % 2 == 1 {
                    return Ok(ValidationResult::Incomplete);
                }
            }
        }
        Ok(ValidationResult::Valid(None))
    }
}

fn resolve_workspace_cwd(cwd: Option<PathBuf>) -> Result<PathBuf> {
    match cwd {
        Some(p) => {
            let p = if p.is_absolute() {
                p
            } else {
                std::env::current_dir()?.join(p)
            };
            std::fs::canonicalize(&p).with_context(|| format!("无法解析 --cwd: {}", p.display()))
        }
        None => Ok(workspace::discover_git_root(&std::env::current_dir()?)),
    }
}

fn main() -> Result<()> {
    security::harden_process();
    ui::init_host_ipc();
    let mut cli = Cli::parse();
    security::set_allow_sensitive_files(cli.allow_sensitive_files);
    security::set_no_record(cli.no_record);
    use std::io::IsTerminal;
    let cwd = resolve_workspace_cwd(cli.cwd.take())?;
    if !cli.classic
        && std::env::var_os("ORIGINAL_AGENT_HOST").is_none()
        && cli.subscription.is_none()
        && cli.print.is_none()
        && cli.message.is_empty()
        && std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal()
    {
        // Fullscreen host runs a pure synchronous PTY event loop — avoid spawning a Tokio threadpool here.
        return terminal::run(&cwd);
    }

    if let Some(client) = cli.subscription.take() {
        return subscription::launch(client, &cwd);
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("初始化异步运行时失败")?;
    rt.block_on(async_main(cli, cwd))
}

async fn async_main(cli: Cli, cwd: PathBuf) -> Result<()> {
    shell::set_timeout_limit(cli.command_timeout);
    tool_display::SHOW_THINKING.store(cli.show_thinking, std::sync::atomic::Ordering::Relaxed);
    tools::set_shell_enabled(cli.allow_shell);
    shell::enable_prompts();
    tool_display::SHOW_TOOLS.store(cli.show_tools, std::sync::atomic::Ordering::Relaxed);

    load_dotenv();
    let oneshot = if let Some(p) = cli.print {
        Some(p)
    } else if !cli.message.is_empty() {
        Some(cli.message.join(" "))
    } else {
        None
    };

    let mut cfg = Config::load()?;
    archive::start(&cwd, &cfg.model, cli.no_record)?;
    // Apply ANTHROPIC_BASE_URL / OPENAI_BASE_URL only to runtime config, never silently
    // mutating `cfg.base_url` that gets written back to config.json by /settings or /theme.
    let mut runtime_cfg = cfg.clone();
    if let Ok(v) = std::env::var("ANTHROPIC_BASE_URL").or_else(|_| std::env::var("OPENAI_BASE_URL"))
    {
        let v = v.trim().to_string();
        if !v.is_empty() {
            runtime_cfg.base_url = v;
        }
    }
    let max_tokens = cli.max_tokens.unwrap_or(cfg.max_tokens);
    let budget_tokens = cli.budget_tokens.unwrap_or(cfg.budget_tokens);
    anyhow::ensure!(
        max_tokens > 0 && budget_tokens > 0,
        "Token limits must be positive"
    );

    let initially_logged_in = runtime_cfg.is_local_ready()
        || (runtime_cfg.effective_api_key().is_some()
            && !runtime_cfg.model.trim().is_empty()
            && !runtime_cfg.base_url.trim().is_empty());
    let session: SharedSession = Arc::new(Mutex::new(SessionState::from_config(
        &runtime_cfg,
        initially_logged_in,
    )));

    let mut agent = OriginalAgent::new(
        cwd.clone(),
        if cfg.model.is_empty() {
            "model".into()
        } else {
            cfg.model.clone()
        },
        cfg.effort,
        max_tokens,
    )?;
    agent.set_provider(runtime_cfg.provider, runtime_cfg.context_window);
    let runtime = agent.runtime_handle();

    let mut anthropic_messages: Vec<MessageParam> = Vec::new();
    let mut openai_messages: Vec<ChatMessage> = Vec::new();

    let mut backend: Option<Backend> = if initially_logged_in {
        match build_backend(&runtime_cfg).await {
            Ok(b) => {
                if let Some(url) = b.base_url() {
                    session.lock().unwrap().base_url = url.to_string();
                }
                Some(b)
            }
            Err(e) if oneshot.is_none() && runtime_cfg.provider == ProviderId::Local => {
                eprintln!("本地模型启动失败: {e:#}\n可输入 /login 重新选择模型或接入方式。");
                session.lock().unwrap().logged_in = false;
                None
            }
            Err(e) => return Err(e),
        }
    } else {
        None
    };

    if oneshot.is_none() {
        let s = session.lock().unwrap();
        ui::print_startup(&cwd, &s, &cfg);
        ui::emit_host_status(&s, &cfg);
    }

    let mut auto_verify = cli.auto_verify;

    if let Some(text) = oneshot {
        let backend = backend
            .as_ref()
            .context("一次性模式需要已保存的配置或环境变量 API Key；请先 original → /login")?;
        let initial_files = changes::dirty_files(&cwd);
        let before_revision = changes::revision();
        match backend {
            Backend::Anthropic(c) => {
                run_anthropic_turn(
                    &mut agent,
                    c,
                    &mut anthropic_messages,
                    budget_tokens,
                    &text,
                    &session,
                )
                .await?;
            }
            Backend::OpenAi { client: c, .. } => {
                run_openai_turn(
                    c,
                    &cfg.model,
                    &cwd,
                    &mut openai_messages,
                    &text,
                    max_tokens,
                    &session,
                )
                .await?;
            }
        }
        if cli.auto_verify
            && (changes::revision() != before_revision
                || !changes::changed_paths(&initial_files, &changes::dirty_files(&cwd)).is_empty())
        {
            let command = fsops::suggest_verify_command(&cwd)
                .context("无法自动验证：未检测到支持的项目测试命令")?;
            let (code, _, _) = run_verification(command, &cwd);
            anyhow::ensure!(code == 0, "自动验证失败：{command}（退出码 {code}）");
        }
        return Ok(());
    }

    let mut rl = Editor::<ReplHelper, rustyline::history::DefaultHistory>::new()
        .context("初始化 REPL 失败")?;
    rl.set_helper(Some(ReplHelper {
        input_frame: false,
        session: session.clone(),
        cwd: cwd.clone(),
    }));
    rl.bind_sequence(
        KeyEvent(KeyCode::BackTab, Modifiers::NONE),
        EventHandler::Conditional(Box::new(CycleEffortHandler {
            session: session.clone(),
            runtime: runtime.clone(),
        })),
    );
    rl.bind_sequence(
        KeyEvent(KeyCode::F(2), Modifiers::NONE),
        EventHandler::Conditional(Box::new(OpenSettingsHandler)),
    );
    rl.bind_sequence(
        KeyEvent(KeyCode::F(3), Modifiers::NONE),
        EventHandler::Conditional(Box::new(ToggleThinkingHandler {
            session: session.clone(),
        })),
    );
    rl.bind_sequence(
        KeyEvent(KeyCode::F(4), Modifiers::NONE),
        EventHandler::Conditional(Box::new(ToggleShellHandler {
            session: session.clone(),
        })),
    );

    if !cli.no_record {
        if let Ok(hp) = Config::history_path() {
            if let Some(parent) = hp.parent() {
                let _ = security::ensure_private_dir(parent);
            }
            let _ = rl.load_history(&hp);
        }
    }

    loop {
        rl.helper_mut().unwrap().input_frame = true;
        let prompt = "❯ ";
        let input = rl.readline(prompt);
        rl.helper_mut().unwrap().input_frame = false;
        match input {
            Ok(line) => {
                let line = strip_line_continuations(line.trim());
                let line = line.trim().to_string();
                if line.is_empty() {
                    continue;
                }
                if !cli.no_record && !security::contains_potential_secret(&line) {
                    let _ = rl.add_history_entry(line.as_str());
                }

                if let Some(result) = archive::command(&line, &cwd) {
                    match result {
                        Ok(text) => println!("{text}"),
                        Err(e) => eprintln!("{e}"),
                    }
                    continue;
                }
                match commands::parse_slash(&line) {
                    commands::SlashAction::Diff => {
                        println!("{}", changes::diff_styled());
                        continue;
                    }
                    commands::SlashAction::Undo { all } => {
                        match changes::undo(all) {
                            Ok(s) => println!("{s}"),
                            Err(e) => eprintln!("{e}"),
                        }
                        continue;
                    }
                    commands::SlashAction::Exit => {
                        println!("bye");
                        break;
                    }
                    commands::SlashAction::Clear => {
                        anthropic_messages.clear();
                        openai_messages.clear();
                        println!("(对话历史已清空；会话累计用量保留，见 /status)");
                        continue;
                    }
                    commands::SlashAction::Help => {
                        print_help();
                        continue;
                    }
                    commands::SlashAction::Settings => {
                        let current = session.lock().unwrap().effort;
                        println!(
                            "模型 {} · 思考强度 {} · 显示思考 {} · Shell 权限 {} · 自动验证 {} · 主题 {} · 超时 {}s",
                            cfg.model,
                            current.as_str(),
                            if tool_display::thinking_enabled() { "开" } else { "关" },
                            if shell::raw_shell_enabled() { "开" } else { "关" },
                            if auto_verify { "开" } else { "关" },
                            cfg.theme.as_str(),
                            cli.command_timeout,
                        );
                        match choose(
                            "设置项",
                            &[
                                "返回",
                                "调整思考强度 (low/medium/high/max)",
                                "切换显示思考过程 (--show-thinking)",
                                "切换显示工具调用日志 (--show-tools)",
                                "切换本会话 Shell 权限 (--allow-shell)",
                                "切换自动项目验证 (--auto-verify)",
                                "切换面板配色主题 (none/dark/light)",
                            ],
                        ) {
                            Ok(1) => {
                                let levels = [
                                    session::EffortLevel::Low,
                                    session::EffortLevel::Medium,
                                    session::EffortLevel::High,
                                    session::EffortLevel::Max,
                                ];
                                if let Ok(i) = choose(
                                    "设置思考强度",
                                    &["保留当前设置", "Low", "Medium", "High", "Max"],
                                ) {
                                    if i > 0 {
                                        let mut draft = cfg.clone();
                                        draft.effort = levels[i - 1];
                                        match draft.save() {
                                            Ok(()) => {
                                                let mut s = session.lock().unwrap();
                                                s.effort = draft.effort;
                                                runtime.lock().unwrap().effort = draft.effort;
                                                cfg = draft;
                                                ui::emit_host_status(&s, &cfg);
                                                println!("已保存思考强度 {}", cfg.effort.as_str());
                                            }
                                            Err(e) => eprintln!("保存失败: {e}"),
                                        }
                                    }
                                }
                            }
                            Ok(2) => {
                                let next = !tool_display::thinking_enabled();
                                tool_display::SHOW_THINKING
                                    .store(next, std::sync::atomic::Ordering::Relaxed);
                                let s = session.lock().unwrap();
                                ui::emit_host_status(&s, &cfg);
                                println!("显示思考过程: {}", if next { "开" } else { "关" });
                            }
                            Ok(3) => {
                                let next = !tool_display::tools_enabled();
                                tool_display::SHOW_TOOLS
                                    .store(next, std::sync::atomic::Ordering::Relaxed);
                                println!("显示工具调用日志: {}", if next { "开" } else { "关" });
                            }
                            Ok(4) => {
                                let cur = shell::raw_shell_enabled();
                                if cur {
                                    tools::set_shell_enabled(false);
                                    let s = session.lock().unwrap();
                                    ui::emit_host_status(&s, &cfg);
                                    println!("本会话 Shell 权限已关闭（恢复逐次确认）。");
                                } else if matches!(
                                    choose(
                                        "开启本会话免确认 Shell 权限？模型将以当前用户权限执行任意命令",
                                        &["取消", "确认开启（仅本次会话有效）"],
                                    ),
                                    Ok(1)
                                ) {
                                    tools::set_shell_enabled(true);
                                    let s = session.lock().unwrap();
                                    ui::emit_host_status(&s, &cfg);
                                    println!("本会话 Shell 权限已开启（不写入配置文件）。");
                                }
                            }
                            Ok(5) => {
                                auto_verify = !auto_verify;
                                println!("自动项目验证: {}", if auto_verify { "开" } else { "关" });
                            }
                            Ok(6) => {
                                let themes = [
                                    config::Theme::None,
                                    config::Theme::Dark,
                                    config::Theme::Light,
                                ];
                                if let Ok(i) = choose(
                                    "选择面板配色主题",
                                    &["none (终端默认)", "dark (深色面板)", "light (浅色面板)"],
                                ) {
                                    let mut draft = cfg.clone();
                                    draft.effort = session.lock().unwrap().effort;
                                    draft.theme = themes[i];
                                    match draft.save() {
                                        Ok(()) => {
                                            cfg = draft;
                                            let s = session.lock().unwrap();
                                            ui::emit_host_status(&s, &cfg);
                                            println!("面板主题已设为 {}", cfg.theme.as_str());
                                        }
                                        Err(e) => eprintln!("保存失败: {e}"),
                                    }
                                }
                            }
                            _ => {}
                        }
                        continue;
                    }
                    commands::SlashAction::Thinking { state } => {
                        let next = state.unwrap_or_else(|| !tool_display::thinking_enabled());
                        tool_display::SHOW_THINKING
                            .store(next, std::sync::atomic::Ordering::Relaxed);
                        let s = session.lock().unwrap();
                        ui::emit_host_status(&s, &cfg);
                        println!("显示思考过程: {}", if next { "开" } else { "关" });
                        continue;
                    }
                    commands::SlashAction::Tools { state } => {
                        let next = state.unwrap_or_else(|| !tool_display::tools_enabled());
                        tool_display::SHOW_TOOLS.store(next, std::sync::atomic::Ordering::Relaxed);
                        println!("显示工具调用日志: {}", if next { "开" } else { "关" });
                        continue;
                    }
                    commands::SlashAction::Shell { state } => {
                        let cur = shell::raw_shell_enabled();
                        let next = state.unwrap_or(!cur);
                        if !next {
                            tools::set_shell_enabled(false);
                            let s = session.lock().unwrap();
                            ui::emit_host_status(&s, &cfg);
                            println!("本会话 Shell 权限已关闭（恢复逐次确认）。");
                        } else if cur {
                            println!("本会话 Shell 权限已处于开启状态。");
                        } else if matches!(
                            choose(
                                "开启本会话免确认 Shell 权限？模型将以当前用户权限执行任意命令",
                                &["取消", "确认开启（仅本次会话有效）"],
                            ),
                            Ok(1)
                        ) {
                            tools::set_shell_enabled(true);
                            let s = session.lock().unwrap();
                            ui::emit_host_status(&s, &cfg);
                            println!("本会话 Shell 权限已开启（不写入配置文件）。");
                        } else {
                            println!("已取消开启 Shell 权限。");
                        }
                        continue;
                    }
                    commands::SlashAction::Theme { name } => {
                        match name {
                            None => {
                                println!(
                                    "当前面板主题: {}（可用 /theme none|dark|light）",
                                    cfg.theme.as_str()
                                );
                            }
                            Some(raw) => match raw.parse::<config::Theme>() {
                                Ok(t) => {
                                    let mut draft = cfg.clone();
                                    draft.effort = session.lock().unwrap().effort;
                                    draft.theme = t;
                                    match draft.save() {
                                        Ok(()) => {
                                            cfg = draft;
                                            let s = session.lock().unwrap();
                                            ui::emit_host_status(&s, &cfg);
                                            println!("面板主题已设为 {}", cfg.theme.as_str());
                                        }
                                        Err(e) => eprintln!("保存失败: {e}"),
                                    }
                                }
                                Err(e) => eprintln!("{e}"),
                            },
                        }
                        continue;
                    }
                    commands::SlashAction::Resume { id } => {
                        match archive::load_conversation(&cwd, id.as_deref()) {
                            Ok(restored) => {
                                let resumed_id = restored.id;
                                let topic = restored.topic;
                                anthropic_messages.clear();
                                openai_messages.clear();
                                openai_messages.push(ChatMessage {
                                    role: "system".into(),
                                    content: Some(serde_json::Value::String(
                                        agent::system_prompt_text(&cwd),
                                    )),
                                    tool_calls: None,
                                    tool_call_id: None,
                                    name: None,
                                });
                                let mut seen_user = false;
                                let mut restored_count = 0usize;
                                for (role, text) in restored.messages {
                                    if !seen_user && role != "user" {
                                        continue;
                                    }
                                    seen_user = true;
                                    restored_count += 1;
                                    anthropic_messages.push(MessageParam {
                                        role: if role == "assistant" {
                                            MessageRole::Assistant
                                        } else {
                                            MessageRole::User
                                        },
                                        content: MessageParamContent::String(text.clone()),
                                    });
                                    openai_messages.push(ChatMessage {
                                        role,
                                        content: Some(serde_json::Value::String(text)),
                                        tool_calls: None,
                                        tool_call_id: None,
                                        name: None,
                                    });
                                }
                                println!(
                                    "已恢复会话「{topic}」({resumed_id})，共载入 {restored_count} 条消息。"
                                );
                            }
                            Err(e) => eprintln!("恢复失败: {e}"),
                        }
                        continue;
                    }
                    commands::SlashAction::Usage => {
                        let state = session.lock().unwrap();
                        let u = &state.usage;
                        println!("本次会话 · 已记录 {} 轮\n输入 {} tokens · 输出 {} tokens\n缓存读取 {} · 缓存创建 {} · 最近上下文 {} tokens",
                            u.turns, u.input_tokens, u.output_tokens, u.cache_read_tokens, u.cache_creation_tokens, u.last_context_tokens);
                        continue;
                    }
                    commands::SlashAction::Status => {
                        let s = session.lock().unwrap();
                        ui::print_status_full(&s, &cfg, &cwd);
                        continue;
                    }
                    commands::SlashAction::Privacy => {
                        let stored_mode = if cfg!(windows) {
                            "Windows DPAPI 用户绑定加密 + 所有者 Protected DACL"
                        } else {
                            "Unix 0600 凭据文件 + 0700 目录权限 + 禁用核心转储 (PR_SET_DUMPABLE=0)"
                        };
                        let session_count =
                            archive::list_entries(&cwd).map(|v| v.len()).unwrap_or(0);
                        println!("── 安全与隐私状态 ──");
                        println!("凭据保护      : {stored_mode}");
                        println!(
                            "敏感文件拦截  : {}",
                            if security::allow_sensitive_files() {
                                "已放行（--allow-sensitive-files）"
                            } else {
                                "已开启（默认拦截 .env / 私钥 / 凭据文件）"
                            }
                        );
                        println!(
                            "本地会话归档  : {}（当前项目共 {} 条，自动原地脱敏密钥/Token/PEM）",
                            if archive::is_recording() {
                                "开启"
                            } else {
                                "关闭（--no-record 无痕模式）"
                            },
                            session_count
                        );
                        println!(
                            "命令行历史    : {}",
                            if cli.no_record {
                                "无痕模式（不写入 ~/.original-agent/history）"
                            } else {
                                "开启（自动过滤疑似密钥行并限制文件权限）"
                            }
                        );
                        println!(
                            "出站凭据脱敏  : {}",
                            if security::allow_sensitive_files() {
                                "已关闭（--allow-sensitive-files）"
                            } else {
                                "已开启（工具结果发送至云端模型前自动脱敏 Token/JWT/PEM/URL 密码）"
                            }
                        );
                        println!("子进程隔离    : 已开启（bash / verify / office / llama-server 剥离全部 API Key 环境变量）");
                        println!("HTTP 重定向   : 已禁用（防止凭据随 30x 跳转泄露或 SSRF，阻断云元数据地址）");
                        println!("终端 IPC 鉴权 : 已开启（每会话随机令牌校验 OSC 7700，拦截 OSC 52 剪贴板序列）");
                        println!("清理命令      : /history delete <ID> · /history clear · /history clear all · /privacy purge · --no-record");
                        continue;
                    }
                    commands::SlashAction::PrivacyPurge => {
                        match archive::purge_all() {
                            Ok(removed) => {
                                let _ = rl.clear_history();
                                println!(
                                    "已彻底擦除本地隐私痕迹：清除全部项目会话归档 {removed} 条，并删除命令行历史与本地推理日志。"
                                );
                            }
                            Err(e) => eprintln!("擦除失败: {e}"),
                        }
                        continue;
                    }
                    commands::SlashAction::Login => {
                        enum LoginChoice {
                            Api,
                            Local,
                            Done,
                        }
                        let mode = (|| -> Result<LoginChoice> {
                            match choose(
                                "登录方式",
                                &[
                                    "API",
                                    "本地模型 (GGUF / llama-server，无需运行 Ollama)",
                                    "订阅",
                                ],
                            )? {
                                0 => Ok(LoginChoice::Api),
                                1 => Ok(LoginChoice::Local),
                                _ => {
                                    let clients = [
                                        subscription::Client::Codex,
                                        subscription::Client::Claude,
                                        subscription::Client::Gemini,
                                    ];
                                    let i = choose(
                                        "订阅服务",
                                        &["ChatGPT / Codex", "Claude", "Gemini"],
                                    )?;
                                    subscription::launch(clients[i], &cwd)?;
                                    Ok(LoginChoice::Done)
                                }
                            }
                        })();
                        cfg.effort = session.lock().unwrap().effort;
                        let outcome = match mode {
                            Ok(LoginChoice::Api) => {
                                do_login(&mut rl, &mut cfg, &session, &agent, &mut backend).await
                            }
                            Ok(LoginChoice::Local) => {
                                do_local_login(&mut rl, &mut cfg, &session, &agent, &mut backend)
                                    .await
                            }
                            Ok(LoginChoice::Done) => continue,
                            Err(e) => {
                                eprintln!("登录已结束: {e}");
                                continue;
                            }
                        };
                        if let Err(e) = outcome {
                            eprintln!("登录失败: {e:#}");
                        } else {
                            // Reset chat histories when switching backends.
                            anthropic_messages.clear();
                            openai_messages.clear();
                            let s = session.lock().unwrap();
                            ui::emit_host_status(&s, &cfg);
                        }
                        continue;
                    }
                    commands::SlashAction::Model { name } => {
                        let logged_in = session.lock().map(|s| s.logged_in).unwrap_or(false);
                        if !logged_in {
                            println!("请先 /login。");
                            continue;
                        }
                        let chosen = match name {
                            Some(rest) => Some(rest),
                            None => {
                                let cur_model = session.lock().unwrap().model.clone();
                                println!("当前模型: {cur_model}");
                                let suggested = model_catalog::suggested_models(cfg.provider);
                                if suggested.is_empty()
                                    || !std::io::IsTerminal::is_terminal(&std::io::stdin())
                                {
                                    println!("切换: /model <name>");
                                    None
                                } else {
                                    let mut labels: Vec<String> = vec!["保留当前模型".into()];
                                    for m in suggested {
                                        if *m == cur_model {
                                            labels.push(format!("{m} (当前)"));
                                        } else {
                                            labels.push((*m).to_string());
                                        }
                                    }
                                    labels.push("手动输入模型名".into());
                                    let refs: Vec<&str> =
                                        labels.iter().map(String::as_str).collect();
                                    match choose("切换模型", &refs) {
                                        Ok(0) | Err(_) => None,
                                        Ok(i) if i <= suggested.len() => {
                                            Some(suggested[i - 1].to_string())
                                        }
                                        Ok(_) => rl
                                            .readline("模型 ID: ")
                                            .ok()
                                            .map(|s| s.trim().to_string())
                                            .filter(|s| !s.is_empty()),
                                    }
                                }
                            }
                        };
                        if let Some(rest) = chosen {
                            cfg.effort = session.lock().unwrap().effort;
                            cfg.model = rest;
                            apply_model_pricing_and_context(&mut cfg);
                            let _ = cfg.save();
                            {
                                let mut s = session.lock().unwrap();
                                s.model = cfg.model.clone();
                                s.context_window = cfg.context_window;
                            }
                            agent.set_model(cfg.model.clone());
                            agent.set_provider(cfg.provider, cfg.context_window);
                            {
                                let s = session.lock().unwrap();
                                ui::emit_host_status(&s, &cfg);
                            }
                            println!("model → {}", cfg.model);
                        }
                        continue;
                    }
                    commands::SlashAction::Unknown(cmd) => {
                        println!("未知命令: {cmd}（试试 /help）");
                        continue;
                    }
                    commands::SlashAction::NotSlash => {}
                }

                let logged_in = session.lock().map(|s| s.logged_in).unwrap_or(false);
                if !logged_in || backend.is_none() {
                    println!("尚未登录，无法调用模型。请先输入 /login。");
                    continue;
                }

                let initial_files = changes::dirty_files(&cwd);
                let before_revision = changes::revision();
                let mut previous_files = initial_files.clone();
                let mut turn_text = line.clone();
                let mut previous_feedback = None;
                let _busy = BusyGuard::start();
                for attempt in 0..=3 {
                    let attempt_revision = changes::revision();
                    let saved_anthropic_len = anthropic_messages.len();
                    let saved_openai_len = openai_messages.len();
                    let interrupted;
                    let result = match backend.as_ref().unwrap() {
                        Backend::Anthropic(c) => {
                            tokio::select! {
                                res = run_anthropic_turn(
                                    &mut agent,
                                    c,
                                    &mut anthropic_messages,
                                    budget_tokens,
                                    &turn_text,
                                    &session,
                                ) => {
                                    interrupted = false;
                                    res
                                }
                                _ = tokio::signal::ctrl_c() => {
                                    shell::cancel_active_subprocesses();
                                    interrupted = true;
                                    Ok(())
                                }
                            }
                        }
                        Backend::OpenAi { client: c, .. } => {
                            tokio::select! {
                                res = run_openai_turn(
                                    c,
                                    &cfg.model,
                                    &cwd,
                                    &mut openai_messages,
                                    &turn_text,
                                    max_tokens,
                                    &session,
                                ) => {
                                    interrupted = false;
                                    res
                                }
                                _ = tokio::signal::ctrl_c() => {
                                    shell::cancel_active_subprocesses();
                                    interrupted = true;
                                    Ok(())
                                }
                            }
                        }
                    };
                    if interrupted {
                        anthropic_messages.truncate(saved_anthropic_len);
                        openai_messages.truncate(saved_openai_len);
                        eprintln!("\n(已中断本轮请求)");
                        break;
                    }
                    if let Err(err) = result {
                        eprintln!("错误: {err:#}");
                        break;
                    } else {
                        let s = session.lock().unwrap();
                        ui::print_turn_footer(&s, &cfg);
                        ui::emit_host_status(&s, &cfg);
                    }
                    let now = changes::dirty_files(&cwd);
                    let external = changes::changed_paths(&previous_files, &now);
                    previous_files = now;
                    if changes::revision() == attempt_revision && external.is_empty() {
                        if attempt > 0 {
                            println!("上次验证失败。本轮未记录到新的工作区改动，自动重试已停止。");
                        }
                        break;
                    }
                    if !auto_verify {
                        println!("Verification: not run automatically");
                        break;
                    }
                    let Some(command) = fsops::suggest_verify_command(&cwd) else {
                        println!("Verification: no supported project command");
                        break;
                    };
                    let (code, out, err) = run_verification(command, &cwd);
                    if code == 0 {
                        break;
                    }
                    if attempt == 3 {
                        break;
                    }
                    turn_text = repair_feedback(command, code, &out, &err, &mut previous_feedback);
                }
                let mut files = changes::paths_since(before_revision);
                files.extend(changes::changed_paths(
                    &initial_files,
                    &changes::dirty_files(&cwd),
                ));
                if !files.is_empty() {
                    println!("本轮文件编辑（{}）", files.len());
                    for path in &files {
                        println!("  {}", path.strip_prefix(&cwd).unwrap_or(path).display());
                    }
                    archive::record("edited_files", serde_json::json!(files));
                }
            }
            Err(ReadlineError::Interrupted) => {
                println!("^C（再输入 /exit 退出）");
            }
            Err(ReadlineError::Eof) => {
                println!("bye");
                break;
            }
            Err(err) => {
                eprintln!("读取输入失败: {err}");
                break;
            }
        }
    }

    if !cli.no_record {
        if let Ok(hp) = Config::history_path() {
            if let Some(parent) = hp.parent() {
                let _ = security::ensure_private_dir(parent);
            }
            if rl.save_history(&hp).is_ok() {
                let _ = security::restrict_path_owner_only(&hp, false);
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod wire_tests {
    use crate::commands::{parse_slash, SlashAction};
    use crate::session::EffortLevel;

    #[test]
    fn compact_only_repeated_repair_evidence() {
        let mut last = None;
        let err = "failure location ".repeat(160);
        let first = super::repair_feedback("cargo test", 1, "", &err, &mut last);
        let repeated = super::repair_feedback("cargo test", 1, "", &err, &mut last);
        assert!(first.contains(&err) && repeated.len() < first.len() / 4);
        assert!(
            super::repair_feedback("cargo test", 1, "", "changed failure", &mut last)
                .contains("changed failure")
        );
    }

    #[test]
    fn middle_diagnostic_survives_clipping() {
        let log = format!(
            "{}\nerror: broken fixture\n  --> src/lib.rs:42\n{}",
            "a".repeat(4000),
            "z".repeat(4000)
        );
        assert!(super::repair_excerpt(&log).contains("src/lib.rs:42"));
    }

    #[test]
    fn verification_permission_is_independent() {
        use clap::Parser;
        let cli = super::Cli::try_parse_from(["original", "--auto-verify"]).unwrap();
        assert!(cli.auto_verify && !cli.allow_shell);
    }

    #[test]
    fn repair_log_preserves_boundaries_and_unicode() {
        let exact = "中".repeat(3000);
        assert_eq!(super::repair_excerpt(&exact), exact);
        let long = format!("{}忽略{}", "前".repeat(1500), "后".repeat(1500));
        let excerpt = super::repair_excerpt(&long);
        assert!(excerpt.starts_with(&"前".repeat(1500)));
        assert!(excerpt.ends_with(&"后".repeat(1500)));
        assert!(excerpt.contains("2 characters omitted"));
    }

    #[test]
    fn custom_tools_omit_server_type() {
        let tool = claudius::ToolUnionParam::new_custom_tool(
            "read".into(),
            serde_json::json!({"type":"object"}),
        );
        let value = serde_json::to_value(&tool).unwrap();
        assert!(value.get("type").is_none());
        assert_eq!(value["name"], "read");
        assert_eq!(value["input_schema"]["type"], "object");
    }

    #[test]
    fn repl_slash_contract() {
        assert_eq!(parse_slash("/exit"), SlashAction::Exit);
        assert_eq!(parse_slash("/clear"), SlashAction::Clear);
        assert_eq!(parse_slash("/help"), SlashAction::Help);
        assert_eq!(parse_slash("/status"), SlashAction::Status);
        assert_eq!(parse_slash("/login"), SlashAction::Login);
        assert_eq!(
            parse_slash("/model demo"),
            SlashAction::Model {
                name: Some("demo".into())
            }
        );
    }

    #[test]
    fn effort_cycles_like_shift_tab() {
        assert_eq!(EffortLevel::Low.cycle(), EffortLevel::Medium);
        assert_eq!(EffortLevel::Medium.cycle(), EffortLevel::High);
        assert_eq!(EffortLevel::High.cycle(), EffortLevel::Max);
    }

    #[test]
    fn anthropic_client_debug_redacts_api_key() {
        let client = claudius::Anthropic::new(Some("sk-ant-leak-check-12345".into())).unwrap();
        let dbg = format!("{client:?}");
        assert!(
            !dbg.contains("sk-ant-leak-check-12345"),
            "Anthropic Debug leaked key: {dbg}"
        );
    }

    #[test]
    fn sanitize_pasted_secret_strips_newlines_and_control_chars() {
        assert_eq!(
            super::sanitize_pasted_secret("sk-ant-123\r\n\x1b[201~"),
            "sk-ant-123"
        );
    }

    #[test]
    fn cli_supports_allow_sensitive_files_opt_in() {
        use clap::Parser;
        let def = super::Cli::try_parse_from(["original"]).unwrap();
        assert!(!def.allow_sensitive_files);
        let opt = super::Cli::try_parse_from(["original", "--allow-sensitive-files"]).unwrap();
        assert!(opt.allow_sensitive_files);
    }
}

#[cfg(test)]
mod verification_permission_tests {
    use super::*;
    #[test]
    fn automatic_verification_accepts_both_permission_modes() {
        assert!(Cli::try_parse_from(["original", "--auto-verify"]).is_ok());
        assert!(Cli::try_parse_from(["original", "--allow-shell", "--auto-verify"]).is_ok());
    }
}
