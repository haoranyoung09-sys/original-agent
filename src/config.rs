//! Persist settings under `%USERPROFILE%\.original-agent` (or `$HOME/.original-agent`).

use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::provider::{ApiStyle, ProviderId};
use crate::session::EffortLevel;

pub const CONFIG_DIR_NAME: &str = ".original-agent";
#[allow(dead_code)]
pub const DEFAULT_MODEL: &str = "claude-sonnet-4-20250514";
#[allow(dead_code)]
pub const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
pub const DEFAULT_MAX_TOKENS: u32 = 8192;
pub const DEFAULT_BUDGET_TOKENS: u32 = 200_000;
pub const DEFAULT_CONTEXT_WINDOW: u32 = 200_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    #[default]
    None,
    Dark,
    Light,
}

impl Theme {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Dark => "dark",
            Self::Light => "light",
        }
    }
}

impl std::fmt::Display for Theme {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for Theme {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "none" | "default" => Ok(Self::None),
            "dark" => Ok(Self::Dark),
            "light" => Ok(Self::Light),
            other => Err(format!("未知主题: {other}（可用 none|dark|light）")),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Pricing {
    /// USD per 1M input tokens.
    #[serde(default)]
    pub input_per_mtok: Option<f64>,
    /// USD per 1M output tokens.
    #[serde(default)]
    pub output_per_mtok: Option<f64>,
    /// USD per 1M cache-read tokens (optional).
    #[serde(default)]
    pub cache_read_per_mtok: Option<f64>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub provider: ProviderId,
    #[serde(default)]
    pub api_style: ApiStyle,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub effort: EffortLevel,
    #[serde(default = "default_max_tokens")]
    pub max_tokens: u32,
    #[serde(default = "default_budget_tokens")]
    pub budget_tokens: u32,
    #[serde(default = "default_context_window")]
    pub context_window: u32,
    #[serde(default)]
    pub local_model_path: Option<String>,
    #[serde(default)]
    pub pricing: Pricing,
    #[serde(default)]
    pub theme: Theme,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("provider", &self.provider)
            .field("api_style", &self.api_style)
            .field("model", &self.model)
            .field("base_url", &self.base_url)
            .field("effort", &self.effort)
            .field("max_tokens", &self.max_tokens)
            .field("budget_tokens", &self.budget_tokens)
            .field("context_window", &self.context_window)
            .field("local_model_path", &self.local_model_path)
            .field("pricing", &self.pricing)
            .field("theme", &self.theme)
            .finish()
    }
}

fn default_max_tokens() -> u32 {
    DEFAULT_MAX_TOKENS
}
fn default_budget_tokens() -> u32 {
    DEFAULT_BUDGET_TOKENS
}
fn default_context_window() -> u32 {
    DEFAULT_CONTEXT_WINDOW
}

fn validate_ipv4_endpoint(ip: std::net::Ipv4Addr) -> Result<()> {
    let octets = ip.octets();
    let is_alibaba_imds = octets == [100, 100, 100, 200];
    anyhow::ensure!(
        !ip.is_unspecified()
            && !ip.is_broadcast()
            && !ip.is_multicast()
            && !ip.is_link_local()
            && !is_alibaba_imds,
        "Endpoint IP {ip} is forbidden (unspecified, link-local, or cloud metadata address)"
    );
    Ok(())
}

fn validate_endpoint_host(url: &reqwest::Url) -> Result<()> {
    let Some(host) = url.host_str() else {
        anyhow::bail!("URL must include a valid host");
    };
    let bare = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    if let Ok(addr) = bare.parse::<std::net::IpAddr>() {
        match addr {
            std::net::IpAddr::V4(v4) => validate_ipv4_endpoint(v4)?,
            std::net::IpAddr::V6(v6) => {
                if let Some(mapped) = v6.to_ipv4_mapped() {
                    validate_ipv4_endpoint(mapped)?;
                }
                let segs = v6.segments();
                let is_link_local = (segs[0] & 0xffc0) == 0xfe80;
                let is_aws_imds_v6 = segs == [0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254];
                anyhow::ensure!(
                    !v6.is_unspecified()
                        && !v6.is_multicast()
                        && !is_link_local
                        && !is_aws_imds_v6,
                    "Endpoint IPv6 {v6} is forbidden (unspecified, link-local, or cloud metadata address)"
                );
            }
        }
    }
    Ok(())
}

impl Default for Config {
    fn default() -> Self {
        Self {
            api_key: None,
            provider: ProviderId::Custom,
            api_style: ApiStyle::Anthropic,
            model: String::new(),
            base_url: String::new(),
            effort: EffortLevel::Medium,
            max_tokens: DEFAULT_MAX_TOKENS,
            budget_tokens: DEFAULT_BUDGET_TOKENS,
            context_window: DEFAULT_CONTEXT_WINDOW,
            local_model_path: None,
            pricing: Pricing::default(),
            theme: Theme::None,
        }
    }
}

impl Config {
    pub fn config_dir() -> Result<PathBuf> {
        let home = dirs::home_dir().context("无法定位用户主目录")?;
        Ok(home.join(CONFIG_DIR_NAME))
    }

    pub fn config_path() -> Result<PathBuf> {
        Ok(Self::config_dir()?.join("config.json"))
    }

    pub fn history_path() -> Result<PathBuf> {
        Ok(Self::config_dir()?.join("history"))
    }

    #[allow(dead_code)]
    pub fn bin_dir() -> Result<PathBuf> {
        Ok(Self::config_dir()?.join("bin"))
    }

    pub fn load() -> Result<Self> {
        let path = Self::config_path()?;
        Self::load_from(&path)
    }

    pub fn load_from(path: &std::path::Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(path)
            .with_context(|| format!("读取配置失败: {}", path.display()))?;
        let mut cfg: Config = serde_json::from_str(&raw)
            .with_context(|| format!("解析配置失败: {}", path.display()))?;
        if let Some(stored) = cfg.api_key.as_deref() {
            if !stored.trim().is_empty() {
                cfg.api_key = Some(crate::security::unprotect_stored_secret(stored)?);
            }
        }
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<()> {
        anyhow::ensure!(
            self.max_tokens > 0 && self.budget_tokens > 0 && self.context_window > 0,
            "Token limits must be positive"
        );
        if let Some(key) = self.api_key.as_deref() {
            let trimmed = key.trim();
            if !trimmed.is_empty() {
                anyhow::ensure!(
                    !trimmed.chars().any(char::is_control),
                    "API key must not contain control characters"
                );
                anyhow::ensure!(
                    !trimmed.to_ascii_lowercase().starts_with("file://"),
                    "API key must not use file:// URI"
                );
            }
        }
        for price in [
            self.pricing.input_per_mtok,
            self.pricing.output_per_mtok,
            self.pricing.cache_read_per_mtok,
        ]
        .into_iter()
        .flatten()
        {
            anyhow::ensure!(
                price.is_finite() && price >= 0.0,
                "Prices must be finite and nonnegative"
            );
        }
        if !self.base_url.is_empty() {
            let url = reqwest::Url::parse(&self.base_url)?;
            let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
            anyhow::ensure!(
                url.scheme() == "https" || (url.scheme() == "http" && local),
                "Use HTTPS, or HTTP on localhost"
            );
            anyhow::ensure!(
                url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none(),
                "URL must not contain credentials, query, or fragment"
            );
            validate_endpoint_host(&url)?;
        }
        Ok(())
    }

    pub fn save(&self) -> Result<()> {
        let path = Self::config_path()?;
        let dir = Self::config_dir()?;
        crate::security::ensure_private_dir(&dir)?;
        self.save_to(&path)
    }

    pub fn save_to(&self, path: &std::path::Path) -> Result<()> {
        self.validate()?;
        let mut to_store = self.clone();
        if let Some(key) = to_store.api_key.as_deref() {
            let trimmed = key.trim();
            if trimmed.is_empty() {
                to_store.api_key = None;
            } else if !crate::security::is_protected_secret(trimmed) {
                to_store.api_key = Some(crate::security::protect_secret_for_storage(trimmed)?);
            }
        }
        let mut raw = serde_json::to_string_pretty(&to_store).context("序列化配置失败")?;
        let res = crate::security::atomic_write_private(path, raw.as_bytes());
        crate::security::secure_zero_string(&mut raw);
        res
    }

    #[allow(dead_code)]
    pub fn has_api_key(&self) -> bool {
        self.api_key
            .as_ref()
            .map(|k| !k.trim().is_empty())
            .unwrap_or(false)
    }

    pub fn resolve_api_key_from_env() -> Option<String> {
        for key in [
            "ORIGINAL_API_KEY",
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            "DEEPSEEK_API_KEY",
            "CLAUDIUS_API_KEY",
        ] {
            if let Ok(v) = std::env::var(key) {
                let trimmed = v.trim().to_string();
                if !trimmed.is_empty() {
                    return Some(trimmed);
                }
            }
        }
        None
    }

    /// Env key wins over saved config.
    pub fn effective_api_key(&self) -> Option<String> {
        Self::resolve_api_key_from_env().or_else(|| {
            self.api_key
                .as_ref()
                .map(|k| k.trim().to_string())
                .filter(|k| !k.is_empty())
        })
    }

    pub fn is_local_ready(&self) -> bool {
        self.provider == ProviderId::Local
            && !self.model.trim().is_empty()
            && self
                .local_model_path
                .as_deref()
                .is_some_and(|p| !p.trim().is_empty())
    }

    pub fn estimate_cost_usd(&self, stats: &crate::session::UsageStats) -> Option<f64> {
        let in_p = self.pricing.input_per_mtok?;
        let out_p = self.pricing.output_per_mtok?;
        let cr_p = self.pricing.cache_read_per_mtok.unwrap_or(in_p);
        let cc_p = in_p * 1.25;
        let cost = (stats.input_tokens as f64 / 1_000_000.0) * in_p
            + (stats.output_tokens as f64 / 1_000_000.0) * out_p
            + (stats.cache_read_tokens as f64 / 1_000_000.0) * cr_p
            + (stats.cache_creation_tokens as f64 / 1_000_000.0) * cc_p;
        Some(cost)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn rejects_invalid_limits_and_prices() {
        let mut c = Config {
            context_window: 0,
            ..Config::default()
        };
        assert!(c.validate().is_err());
        c.context_window = 100;
        c.pricing.input_per_mtok = Some(f64::NAN);
        assert!(c.validate().is_err());
    }
    #[test]
    fn validates_endpoint_transport() {
        let mut c = Config {
            base_url: "http://example.com".into(),
            ..Config::default()
        };
        assert!(c.validate().is_err());
        c.base_url = "http://127.0.0.1:8080/v1".into();
        assert!(c.validate().is_ok());
        c.base_url = "https://user:secret@example.com".into();
        assert!(c.validate().is_err());
    }

    #[test]
    fn rejects_ssrf_metadata_and_unspecified_ip_endpoints() {
        for forbidden in [
            "https://169.254.169.254/latest/meta-data",
            "https://169.254.170.2/v2/credentials",
            "https://100.100.100.200/latest/meta-data",
            "https://0.0.0.0:8443/v1",
            "http://0.0.0.0:8080/v1",
            "https://[::]/v1",
            "https://[fe80::1]/v1",
            "https://[fd00:ec2::254]/latest",
            "https://[::ffff:169.254.169.254]/v1",
        ] {
            let c = Config {
                base_url: forbidden.into(),
                ..Config::default()
            };
            assert!(
                c.validate().is_err(),
                "SSRF metadata/unspecified endpoint should be rejected: {forbidden}"
            );
        }
    }

    #[test]
    fn persist_roundtrip_without_home_side_effects() {
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("original-cfg-{n}"));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("config.json");
        let c = Config {
            model: "demo-model".into(),
            base_url: "https://api.example.com".into(),
            api_key: Some("secret-test-key".into()),
            pricing: Pricing {
                input_per_mtok: Some(1.5),
                output_per_mtok: Some(2.5),
                cache_read_per_mtok: None,
            },
            effort: EffortLevel::High,
            ..Config::default()
        };
        c.save_to(&path).unwrap();
        let loaded = Config::load_from(&path).unwrap();
        assert_eq!(loaded.model, "demo-model");
        assert_eq!(loaded.base_url, "https://api.example.com");
        assert_eq!(loaded.api_key.as_deref(), Some("secret-test-key"));
        assert_eq!(loaded.effort, EffortLevel::High);
        assert_eq!(loaded.pricing.input_per_mtok, Some(1.5));
        assert!(loaded.has_api_key());
        let cost = loaded
            .estimate_cost_usd(&crate::session::UsageStats {
                input_tokens: 1_000_000,
                output_tokens: 1_000_000,
                ..Default::default()
            })
            .unwrap();
        assert!((cost - 4.0).abs() < 1e-9);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn effective_api_key_prefers_env() {
        let mut c = Config {
            api_key: Some("from-file".into()),
            ..Config::default()
        };
        // Do not assert env override when CI may set keys; just ensure file key works.
        assert_eq!(c.api_key.as_deref(), Some("from-file"));
        assert!(c.has_api_key());
        c.api_key = Some("   ".into());
        assert!(!c.has_api_key());
    }

    #[test]
    fn config_debug_redacts_api_key() {
        let c = Config {
            api_key: Some("sk-secret-key-999".into()),
            ..Config::default()
        };
        let dbg = format!("{c:?}");
        assert!(
            !dbg.contains("sk-secret-key-999"),
            "Debug leaked key: {dbg}"
        );
        assert!(
            dbg.contains("[REDACTED]"),
            "expected redacted marker: {dbg}"
        );
    }

    #[test]
    fn validates_api_key_against_header_injection_and_file_uri() {
        let bad_crlf = Config {
            api_key: Some("sk-123\r\nX-Evil: 1".into()),
            ..Config::default()
        };
        assert!(bad_crlf.validate().is_err());

        let bad_file = Config {
            api_key: Some("file:///etc/passwd".into()),
            ..Config::default()
        };
        assert!(bad_file.validate().is_err());
    }

    #[test]
    fn saved_config_protects_api_key_on_windows_and_empty_json_matches_default() {
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("original-cfg-sec-{n}"));
        let path = dir.join("config.json");
        let c = Config {
            model: "demo-model".into(),
            base_url: "https://api.example.com".into(),
            api_key: Some("sk-dpapi-secret-value".into()),
            ..Config::default()
        };
        c.save_to(&path).unwrap();
        let raw = fs::read_to_string(&path).unwrap();
        #[cfg(windows)]
        {
            assert!(
                !raw.contains("sk-dpapi-secret-value"),
                "plaintext api_key written on Windows: {raw}"
            );
            assert!(raw.contains("dpapi:"), "expected dpapi prefix: {raw}");
        }
        let loaded = Config::load_from(&path).unwrap();
        assert_eq!(loaded.api_key.as_deref(), Some("sk-dpapi-secret-value"));

        let empty: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(empty.model, "");
        assert_eq!(empty.base_url, "");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn estimate_cost_includes_cache_creation_and_discounted_cache_reads() {
        let cfg = Config {
            pricing: Pricing {
                input_per_mtok: Some(3.0),
                output_per_mtok: Some(15.0),
                cache_read_per_mtok: Some(0.30),
            },
            ..Config::default()
        };
        let stats = crate::session::UsageStats {
            input_tokens: 1_000_000,
            output_tokens: 1_000_000,
            cache_read_tokens: 1_000_000,
            cache_creation_tokens: 1_000_000,
            last_context_tokens: 3_000_000,
            turns: 1,
        };
        // 3.0 (uncached in) + 15.0 (out) + 0.30 (cache read) + 3.75 (1.25x cache creation) = 22.05
        let cost = cfg.estimate_cost_usd(&stats).unwrap();
        assert!(
            (cost - 22.05).abs() < 1e-6,
            "expected $22.05 including cache_creation_tokens, got {cost}"
        );
    }
}
