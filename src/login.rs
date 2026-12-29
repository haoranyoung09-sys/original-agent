//! Interactive login flows, model catalog syncing, and modal selector helpers.

use std::sync::Arc;

use anyhow::Result;
use rustyline::{
    Cmd, ConditionalEventHandler, Editor, Event, EventContext, EventHandler, KeyCode, KeyEvent,
    Modifiers, RepeatCount,
};

use crate::agent::OriginalAgent;
use crate::config::{self, Config};
use crate::provider::{presets, ApiStyle, ProviderId};
use crate::session::SharedSession;
use crate::{
    archive, build_backend, local_model, model_catalog, security, ui, Backend, ReplHelper,
};

pub(crate) struct ModalGuard;

impl ModalGuard {
    pub(crate) fn start() -> Self {
        ui::emit_host_modal(true);
        Self
    }
}

impl Drop for ModalGuard {
    fn drop(&mut self) {
        ui::emit_host_modal(false);
    }
}

// A dedicated editor keeps menu bindings out of the conversation and its history.
pub(crate) fn choose(title: &str, options: &[&str]) -> Result<usize> {
    use std::io::{IsTerminal, Write};
    anyhow::ensure!(!options.is_empty(), "菜单没有可选项");
    anyhow::ensure!(std::io::stdin().is_terminal(), "登录菜单需要交互终端");
    let _modal = ModalGuard::start();
    let mut menu = rustyline::DefaultEditor::new()?;
    use std::sync::atomic::{AtomicIsize, Ordering};
    struct Step(Arc<AtomicIsize>, isize);
    impl ConditionalEventHandler for Step {
        fn handle(&self, _: &Event, _: RepeatCount, _: bool, _: &EventContext) -> Option<Cmd> {
            self.0.store(self.1, Ordering::Relaxed);
            Some(Cmd::AcceptLine)
        }
    }
    let direction = Arc::new(AtomicIsize::new(0));
    for (key, step) in [(KeyCode::Up, -1), (KeyCode::Down, 1)] {
        menu.bind_sequence(
            KeyEvent(key, Modifiers::NONE),
            EventHandler::Conditional(Box::new(Step(direction.clone(), step))),
        );
    }
    menu.bind_sequence(KeyEvent(KeyCode::Esc, Modifiers::NONE), Cmd::Interrupt);
    println!("{title}（↑↓ 选择，Enter 确认，Esc 取消）");
    let mut index = 0;
    loop {
        for (i, label) in options.iter().enumerate() {
            println!("{} {label}", if i == index { ">" } else { " " });
        }
        let line = menu.readline("")?;
        match direction.swap(0, Ordering::Relaxed) {
            -1 => index = (index + options.len() - 1) % options.len(),
            1 => index = (index + 1) % options.len(),
            0 if line.is_empty() => return Ok(index),
            _ => (),
        }
        print!("\x1b[{}A\r\x1b[J", options.len() + 1);
        std::io::stdout().flush()?;
    }
}

/// Fill context window + token prices from the built-in public catalog.
/// Unknown models keep existing values (e.g. provider preset) and print a note.
pub(crate) fn apply_model_pricing_and_context(cfg: &mut Config) {
    match model_catalog::lookup(&cfg.model) {
        Some(d) => {
            cfg.context_window = d.context_window;
            cfg.pricing.input_per_mtok = Some(d.input_per_mtok);
            cfg.pricing.output_per_mtok = Some(d.output_per_mtok);
            if let Some(cr) = d.cache_read_per_mtok {
                cfg.pricing.cache_read_per_mtok = Some(cr);
            }
            println!(
                "已按公开资料自动填写（{}）: 上下文 {} tokens · 输入 ${}/1M · 输出 ${}/1M",
                d.note, d.context_window, d.input_per_mtok, d.output_per_mtok
            );
        }
        None => {
            if cfg.context_window == 0 {
                cfg.context_window = config::DEFAULT_CONTEXT_WINDOW;
            }
            let pin = cfg
                .pricing
                .input_per_mtok
                .map(|v| format!("{v}"))
                .unwrap_or_else(|| "—".into());
            let pout = cfg
                .pricing
                .output_per_mtok
                .map(|v| format!("{v}"))
                .unwrap_or_else(|| "—".into());
            println!(
                "未找到模型「{}」的公开定价/上下文，保留当前值（上下文 {} · 输入 {} · 输出 {}）；费用估算可能不准。",
                cfg.model, cfg.context_window, pin, pout
            );
        }
    }
}

pub(crate) fn sanitize_pasted_secret(text: &str) -> String {
    security::sanitize_terminal_text(text)
        .chars()
        .filter(|c| !c.is_control() && *c != '\r' && *c != '\n')
        .collect()
}

pub(crate) fn read_secret(prompt: &str) -> Result<String> {
    use crossterm::event::{
        self, DisableBracketedPaste, EnableBracketedPaste, Event as CEvent, KeyCode as CKeyCode,
        KeyEventKind, KeyModifiers as CMods,
    };
    use crossterm::execute;
    use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
    use std::io::{IsTerminal, Write};

    let _modal = ModalGuard::start();
    print!("{prompt}");
    std::io::stdout().flush()?;
    if !std::io::stdin().is_terminal() {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        return Ok(line.trim_end_matches(&['\r', '\n'][..]).to_string());
    }

    struct RawGuard;
    impl Drop for RawGuard {
        fn drop(&mut self) {
            let _ = execute!(std::io::stdout(), DisableBracketedPaste);
            let _ = disable_raw_mode();
        }
    }
    enable_raw_mode()?;
    let _ = execute!(std::io::stdout(), EnableBracketedPaste);
    let _guard = RawGuard;
    let mut buf = String::new();
    loop {
        match event::read()? {
            CEvent::Paste(pasted) => {
                let clean = sanitize_pasted_secret(&pasted);
                if !clean.is_empty() {
                    let count = clean.chars().count();
                    buf.push_str(&clean);
                    print!("{}", "*".repeat(count));
                    std::io::stdout().flush()?;
                }
            }
            CEvent::Key(key) => {
                if key.kind == KeyEventKind::Release {
                    continue;
                }
                match key.code {
                    CKeyCode::Enter => {
                        println!("\r");
                        return Ok(buf);
                    }
                    CKeyCode::Esc => {
                        security::secure_zero_string(&mut buf);
                        println!("\r");
                        anyhow::bail!("已取消输入");
                    }
                    CKeyCode::Char('c') if key.modifiers.contains(CMods::CONTROL) => {
                        security::secure_zero_string(&mut buf);
                        println!("\r");
                        anyhow::bail!("已取消输入");
                    }
                    CKeyCode::Backspace => {
                        if buf.pop().is_some() {
                            print!("\x08 \x08");
                            std::io::stdout().flush()?;
                        }
                    }
                    CKeyCode::Char(c) if !key.modifiers.contains(CMods::CONTROL) => {
                        buf.push(c);
                        print!("*");
                        std::io::stdout().flush()?;
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

pub(crate) async fn do_login(
    rl: &mut Editor<ReplHelper, rustyline::history::DefaultHistory>,
    cfg: &mut Config,
    session: &SharedSession,
    agent: &OriginalAgent,
    backend: &mut Option<Backend>,
) -> Result<()> {
    let all_presets = presets();
    let labels: Vec<&str> = all_presets.iter().map(|p| p.label).collect();
    let choice = choose("选择服务商", &labels)?;
    let preset = &all_presets[choice];
    let id = preset.id;
    let mut next = cfg.clone();
    next.provider = id;
    next.api_style = preset.api_style;
    next.local_model_path = None;
    next.base_url = if id == ProviderId::Custom {
        rl.readline("服务地址: ")?.trim().to_owned()
    } else {
        preset.default_base_url.into()
    };
    next.model = if id == ProviderId::Custom {
        let prev = if cfg.model.trim().is_empty() || cfg.model == "my-model" {
            preset.default_model
        } else {
            cfg.model.as_str()
        };
        let raw = rl.readline(&format!("模型 ID (留空使用 {prev}): "))?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            prev.to_owned()
        } else {
            trimmed.to_owned()
        }
    } else {
        preset.default_model.into()
    };
    next.context_window = preset.suggest_context_window;
    next.pricing.input_per_mtok = preset.suggest_input_per_mtok;
    next.pricing.output_per_mtok = preset.suggest_output_per_mtok;
    next.pricing.cache_read_per_mtok =
        model_catalog::lookup(&next.model).and_then(|m| m.cache_read_per_mtok);
    if cfg.base_url != next.base_url {
        next.api_key = None;
    }
    let mut key = read_secret("API Key (留空保留原密钥): ")?;
    if !key.trim().is_empty() {
        next.api_key = Some(key.trim().into());
    }
    security::secure_zero_string(&mut key);
    *backend = None;
    let client = build_backend(&next).await?;
    next.save()?;
    if let Some(ref k) = next.api_key {
        archive::register_secret(k);
    }
    *cfg = next;
    *backend = Some(client);
    {
        let mut s = session.lock().unwrap();
        s.logged_in = true;
        s.model = cfg.model.clone();
        s.base_url = cfg.base_url.clone();
        s.effort = cfg.effort;
        s.provider = cfg.provider;
        s.api_style = cfg.api_style;
        s.context_window = cfg.context_window;
    }
    agent.set_model(cfg.model.clone());
    agent.set_effort(cfg.effort);
    agent.set_provider(cfg.provider, cfg.context_window);

    {
        let s = session.lock().unwrap();
        println!("已登录。");
        ui::print_status_line(&s, cfg);
    }
    Ok(())
}

pub(crate) async fn do_local_login(
    rl: &mut Editor<ReplHelper, rustyline::history::DefaultHistory>,
    cfg: &mut Config,
    session: &SharedSession,
    agent: &OriginalAgent,
    backend: &mut Option<Backend>,
) -> Result<()> {
    let discovered = local_model::discover_local_models();
    let mut labels: Vec<String> = discovered.iter().map(|m| m.display_name.clone()).collect();
    labels.push("手动输入 .gguf 文件路径".to_string());
    let label_refs: Vec<&str> = labels.iter().map(String::as_str).collect();
    let title = if discovered.is_empty() {
        "未扫描到 Ollama / 本地模型，请选择"
    } else {
        "选择本地模型（无需运行 Ollama，将通过 llama-server 加载）"
    };
    let choice = choose(title, &label_refs)?;

    let (model_id, gguf_path) = if choice < discovered.len() {
        let picked = &discovered[choice];
        (picked.model_id.clone(), picked.gguf_path.clone())
    } else {
        let raw = rl.readline("GGUF 文件路径: ")?;
        let trimmed = raw.trim().trim_matches('"').trim_matches('\'');
        anyhow::ensure!(!trimmed.is_empty(), "路径不能为空");
        let path = std::path::PathBuf::from(trimmed);
        anyhow::ensure!(path.is_file(), "找不到文件: {}", path.display());
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("local-model")
            .to_string();
        (stem, path)
    };

    let mut next = cfg.clone();
    next.provider = ProviderId::Local;
    next.api_style = ApiStyle::OpenAI;
    next.model = model_id;
    next.local_model_path = Some(gguf_path.to_string_lossy().into_owned());
    next.base_url = "http://127.0.0.1:8080/v1".into();
    next.api_key = None;
    next.context_window = local_model::DEFAULT_LOCAL_CONTEXT_WINDOW;
    next.pricing = config::Pricing::default();

    *backend = None;
    let client = build_backend(&next).await?;
    let active_url = client
        .base_url()
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| next.base_url.clone());
    next.base_url = active_url.clone();
    next.save()?;
    *cfg = next;
    *backend = Some(client);

    {
        let mut s = session.lock().unwrap();
        s.logged_in = true;
        s.model = cfg.model.clone();
        s.base_url = active_url;
        s.effort = cfg.effort;
        s.provider = cfg.provider;
        s.api_style = cfg.api_style;
        s.context_window = cfg.context_window;
    }
    agent.set_model(cfg.model.clone());
    agent.set_effort(cfg.effort);
    agent.set_provider(cfg.provider, cfg.context_window);

    {
        let s = session.lock().unwrap();
        println!("已连接本地模型（未运行 Ollama）。");
        ui::print_status_line(&s, cfg);
    }
    Ok(())
}
