//! Compact tool execution status; never presents synthetic model reasoning.
use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
    time::Instant,
};
static RUNS: OnceLock<Mutex<HashMap<String, (String, Instant)>>> = OnceLock::new();
fn runs() -> &'static Mutex<HashMap<String, (String, Instant)>> {
    RUNS.get_or_init(|| Mutex::new(HashMap::new()))
}
fn safe(text: &str) -> String {
    crate::security::sanitize_terminal_text(text)
        .chars()
        .filter(|c| !c.is_control())
        .take(300)
        .collect()
}
pub fn start(id: &str, name: &str, args: &serde_json::Value) {
    let detail = args
        .get("command")
        .or_else(|| args.get("path"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let title = safe(&format!("{name} {detail}")).trim().to_string();
    let osc_label: String = title
        .chars()
        .map(|ch| {
            if ch == ';' || ch == '\x07' || ch == '\x1b' || ch.is_control() {
                ' '
            } else {
                ch
            }
        })
        .take(48)
        .collect();
    crate::ui::emit_host_osc(&format!("active_tool={osc_label}"));
    if tools_enabled() {
        println!("▶ {title}");
    }
    runs()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id.into(), (title, Instant::now()));
}
pub fn finish(id: &str, success: bool) {
    let remaining = {
        let mut guard = runs().lock().unwrap_or_else(|e| e.into_inner());
        let popped = guard.remove(id);
        let next = guard.values().next().map(|(t, _)| t.clone());
        (popped, next)
    };
    if let Some((title, start)) = remaining.0 {
        status(&title, success, start.elapsed().as_secs_f64());
    }
    let label: String = remaining
        .1
        .unwrap_or_default()
        .chars()
        .map(|ch| {
            if ch == ';' || ch == '\x07' || ch == '\x1b' || ch.is_control() {
                ' '
            } else {
                ch
            }
        })
        .take(48)
        .collect();
    crate::ui::emit_host_osc(&format!("active_tool={label}"));
}
pub fn status(title: &str, success: bool, seconds: f64) {
    if !tools_enabled() {
        return;
    }
    use std::io::IsTerminal;
    let label = format!(
        " {} {} · {:.2}s ",
        if success { "✓" } else { "✗" },
        safe(title),
        seconds
    );
    if crate::ui::color_enabled() && std::io::stdout().is_terminal() {
        println!(
            "\x1b[{}m{}\x1b[0m",
            if success { "42;30" } else { "41;97" },
            label
        );
    } else {
        println!("{label}");
    }
}

pub static SHOW_THINKING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
pub fn thinking_enabled() -> bool {
    SHOW_THINKING.load(std::sync::atomic::Ordering::Relaxed)
}

pub static SHOW_TOOLS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
pub fn tools_enabled() -> bool {
    SHOW_TOOLS.load(std::sync::atomic::Ordering::Relaxed)
}
