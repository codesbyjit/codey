use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const DEFAULT_MODEL: &str = "openrouter/free";
pub const DEFAULT_CONTEXT_WINDOW: usize = 500_000;
pub const DEFAULT_COMPACT_PERCENT: usize = 80;

/// Lower ones would compact all the time. Higher ones leave no room for the answer.
const COMPACT_PERCENTS: std::ops::RangeInclusive<usize> = 10..=95;

/// When the TUI asks before running a tool. See `agent::approval` for the policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case", from = "String")]
pub enum ConfirmationMode {
    #[default]
    Manual,

    AutoSafe,

    AutoAll,
}

impl std::str::FromStr for ConfirmationMode {
    type Err = String;

    /// Also accepts the names used before the three modes existed.
    fn from_str(name: &str) -> Result<Self, Self::Err> {
        match name.trim().to_lowercase().as_str() {
            "manual" | "always" | "dangerous" => Ok(Self::Manual),
            "auto-safe" => Ok(Self::AutoSafe),
            "auto-all" | "never" => Ok(Self::AutoAll),
            other => Err(format!(
                "Unknown confirmation mode `{other}` (expected manual, auto-safe, or auto-all)."
            )),
        }
    }
}

/// Unknown names become `Manual`: a parse error here would make `load_from_disk`
/// discard the whole config, API key included.
impl From<String> for ConfirmationMode {
    fn from(name: String) -> Self {
        name.parse().unwrap_or_default()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub provider: String,
    pub api_key: String,
    pub model: String,
    #[serde(default = "default_base_url")]
    pub base_url: String,
    #[serde(default = "default_context_window")]
    pub context_window: usize,
    /// How full the context window may get, in percent, before Codey compacts it.
    #[serde(
        default = "default_compact_percent",
        deserialize_with = "lenient_percent"
    )]
    pub compact_percent: usize,

    #[serde(default)]
    pub workspace: Option<PathBuf>,
    #[serde(default)]
    pub confirmation_mode: ConfirmationMode,
}

fn default_base_url() -> String {
    "https://openrouter.ai/api/v1/chat/completions".to_string()
}

fn default_context_window() -> usize {
    DEFAULT_CONTEXT_WINDOW
}

fn default_compact_percent() -> usize {
    DEFAULT_COMPACT_PERCENT
}

/// Takes any value: a parse error here would make `load_from_disk` discard the whole
/// config, API key included.
fn lenient_percent<'de, D: serde::Deserializer<'de>>(value: D) -> Result<usize, D::Error> {
    let value = toml::Value::deserialize(value)?;
    let text = value.as_str().map_or(value.to_string(), String::from);
    Ok(parse_percent(&text).unwrap_or(DEFAULT_COMPACT_PERCENT))
}

fn parse_percent(text: &str) -> Option<usize> {
    let number: f64 = text.trim().trim_end_matches('%').trim_end().parse().ok()?;
    // Out of range numbers and NaN become 0 or the largest integer.
    Some(number.round() as usize).filter(|percent| COMPACT_PERCENTS.contains(percent))
}

impl Default for Config {
    fn default() -> Self {
        Self {
            provider: "openrouter".into(),
            api_key: String::new(),
            model: DEFAULT_MODEL.into(),
            base_url: default_base_url(),
            context_window: DEFAULT_CONTEXT_WINDOW,
            compact_percent: DEFAULT_COMPACT_PERCENT,
            workspace: None,
            confirmation_mode: ConfirmationMode::Manual,
        }
    }
}

impl Config {
    pub fn load() -> Result<Self> {
        Self::load_dotenv();
        let mut config = Self::load_from_disk().unwrap_or_default();
        config.apply_env();
        if config.api_key.is_empty() {
            anyhow::bail!("Codey is not configured. Run `codey setup` first.");
        }
        Ok(config)
    }

    pub fn load_or_default() -> Self {
        Self::load_dotenv();
        let mut config = Self::load_from_disk().unwrap_or_default();
        config.apply_env();
        config
    }

    fn load_from_disk() -> Option<Self> {
        let path = config_path()?;
        let content = std::fs::read_to_string(path).ok()?;
        toml::from_str(&content).ok()
    }

    fn load_dotenv() {
        let friendly = [
            ("API_KEY", "CODEY_API_KEY"),
            ("MODEL_NAME", "CODEY_MODEL"),
            ("API_URL", "CODEY_BASE_URL"),
            ("PROVIDER", "CODEY_PROVIDER"),
            ("CONTEXT_WINDOW", "CODEY_CONTEXT_WINDOW"),
            ("COMPACT_PERCENT", "CODEY_COMPACT_PERCENT"),
            ("CONFIRMATION_MODE", "CODEY_CONFIRMATION_MODE"),
            ("WORKSPACE", "CODEY_WORKSPACE"),
        ];

        let mut dir = std::env::current_dir().ok();
        while let Some(base) = dir {
            let candidate = base.join(".env");
            if candidate.is_file() {
                if let Ok(content) = std::fs::read_to_string(&candidate) {
                    for line in content.lines() {
                        let line = line.trim();
                        if line.is_empty() || line.starts_with('#') {
                            continue;
                        }
                        if let Some((key, value)) = line.split_once('=') {
                            let key = key.trim();
                            let value = value.trim().trim_matches(['"', '\'']);

                            if key.starts_with("CODEY_") {
                                set_if_unset(key, value);
                            } else if let Some(target) = friendly.iter().find(|(f, _)| *f == key) {
                                set_if_unset(target.1, value);
                            }
                        }
                    }
                }
            }
            dir = base.parent().map(|p| p.to_path_buf());
        }
    }

    fn apply_env(&mut self) {
        self.apply_vars(|key| std::env::var(key));
    }

    fn apply_vars(&mut self, var: impl Fn(&str) -> Result<String, std::env::VarError>) {
        if let Ok(v) = var("CODEY_PROVIDER") {
            self.provider = v;
        }
        if let Ok(v) = var("CODEY_API_KEY") {
            self.api_key = v;
        }
        if let Ok(v) = var("CODEY_MODEL") {
            self.model = v;
        }
        if let Ok(v) = var("CODEY_BASE_URL") {
            self.base_url = v;
        }
        if let Ok(v) = var("CODEY_CONTEXT_WINDOW") {
            if let Ok(n) = v.parse::<usize>() {
                self.context_window = n;
            }
        }
        if let Some(percent) = var("CODEY_COMPACT_PERCENT")
            .ok()
            .and_then(|v| parse_percent(&v))
        {
            self.compact_percent = percent;
        }
        if let Ok(v) = var("CODEY_WORKSPACE") {
            self.workspace = Some(PathBuf::from(v));
        }
        if let Ok(v) = var("CODEY_CONFIRMATION_MODE") {
            if !v.trim().is_empty() {
                self.confirmation_mode = v.into();
            }
        }
    }

    pub fn save(&self) -> Result<()> {
        let path = config_path().context("could not resolve config path")?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating config dir {}", parent.display()))?;
        }
        let content = toml::to_string_pretty(self)?;
        std::fs::write(&path, content)
            .with_context(|| format!("writing config {}", path.display()))?;
        Ok(())
    }

    pub fn workspace_path(&self) -> PathBuf {
        self.workspace
            .clone()
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."))
    }
}

pub fn config_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("codey").join("config.toml"))
}

fn set_if_unset(key: &str, value: &str) {
    if std::env::var(key).is_err() {
        std::env::set_var(key, value);
    }
}

pub fn config_dir() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("codey"))
}

pub fn data_dir() -> Option<PathBuf> {
    dirs::data_dir().map(|d| d.join("codey"))
}

pub fn user_skills_dir() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("codey").join("skills"))
}

pub fn mcp_config_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("codey").join("mcp.json"))
}

pub fn default_base_url_for(provider: &str) -> &'static str {
    match provider {
        "openrouter" => "https://openrouter.ai/api/v1/chat/completions",
        "openai" => "https://api.openai.com/v1/chat/completions",
        "anthropic" => "https://api.anthropic.com/v1/messages",
        _ => "https://openrouter.ai/api/v1/chat/completions",
    }
}

pub fn config_exists() -> bool {
    config_path().map(|p| p.exists()).unwrap_or(false)
}

pub fn config_display_path() -> String {
    config_path()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "~/.config/codey/config.toml".into())
}

pub fn ensure_dir(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating dir {}", parent.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_base_url_known_providers() {
        assert!(default_base_url_for("openrouter").contains("openrouter"));
        assert!(default_base_url_for("openai").contains("openai"));
        assert!(default_base_url_for("anthropic").contains("anthropic"));
        assert!(default_base_url_for("unknown").contains("openrouter"));
    }

    #[test]
    fn env_overrides_default_config() {
        std::env::set_var("CODEY_MODEL", "openai/gpt-4o");
        std::env::set_var("CODEY_PROVIDER", "openai");
        let config = Config::load_or_default();
        assert_eq!(config.model, "openai/gpt-4o");
        assert_eq!(config.provider, "openai");
        std::env::remove_var("CODEY_MODEL");
        std::env::remove_var("CODEY_PROVIDER");
    }

    const MODE_NAMES: &[(&str, ConfirmationMode)] = &[
        ("manual", ConfirmationMode::Manual),
        ("auto-safe", ConfirmationMode::AutoSafe),
        ("auto-all", ConfirmationMode::AutoAll),
        ("always", ConfirmationMode::Manual),
        ("dangerous", ConfirmationMode::Manual),
        ("never", ConfirmationMode::AutoAll),
        ("no-such-mode", ConfirmationMode::Manual),
    ];

    #[test]
    fn mode_names_load_from_toml_and_keep_the_api_key() {
        for (name, expected) in MODE_NAMES {
            let config: Config = toml::from_str(&format!(
                "provider = \"openrouter\"\napi_key = \"k\"\nmodel = \"m\"\nconfirmation_mode = \"{name}\"\n"
            ))
            .unwrap();
            assert_eq!(config.confirmation_mode, *expected, "{name}");
            assert_eq!(config.api_key, "k");
        }
        let config: Config =
            toml::from_str("provider = \"openrouter\"\napi_key = \"k\"\nmodel = \"m\"\n").unwrap();
        assert_eq!(config.confirmation_mode, ConfirmationMode::Manual);
    }

    #[test]
    fn mode_names_load_from_the_environment_and_keep_the_api_key() {
        let load = |value: &str, saved: ConfirmationMode| {
            let mut config = Config {
                api_key: "k".into(),
                confirmation_mode: saved,
                ..Config::default()
            };
            config.apply_vars(|key| match key {
                "CODEY_CONFIRMATION_MODE" => Ok(value.to_string()),
                _ => Err(std::env::VarError::NotPresent),
            });
            assert_eq!(config.api_key, "k");
            config.confirmation_mode
        };
        for (name, expected) in MODE_NAMES {
            assert_eq!(load(name, ConfirmationMode::AutoAll), *expected, "{name}");
        }
        assert_eq!(
            load("", ConfirmationMode::AutoSafe),
            ConfirmationMode::AutoSafe
        );
    }

    #[test]
    fn saved_mode_names_load_back() {
        for mode in [
            ConfirmationMode::Manual,
            ConfirmationMode::AutoSafe,
            ConfirmationMode::AutoAll,
        ] {
            let config = Config {
                confirmation_mode: mode,
                ..Config::default()
            };
            let text = toml::to_string_pretty(&config).unwrap();
            let loaded: Config = toml::from_str(&text).unwrap();
            assert_eq!(loaded.confirmation_mode, mode);
        }
    }

    #[test]
    fn compact_percent_loads_from_toml_and_never_loses_the_api_key() {
        let load = |line: &str| {
            let text = format!(
                "provider = \"openrouter\"\napi_key = \"k\"\nmodel = \"m\"\ncontext_window = 128000\n{line}\n"
            );
            let config: Config = toml::from_str(&text).unwrap_or_else(|e| panic!("{line}: {e}"));
            assert_eq!(config.api_key, "k");
            assert_eq!(config.context_window, 128_000, "a saved value is kept");
            config.compact_percent
        };
        for (value, expected) in [
            ("60", 60),
            ("62.4", 62),
            ("\"70\"", 70),
            ("\" 70 % \"", 70),
            ("10", 10),
            ("95", 95),
            ("9", 80),
            ("96", 80),
            ("0", 80),
            ("-5", 80),
            ("9223372036854775807", 80),
            ("nan", 80),
            ("inf", 80),
            ("\"\"", 80),
            ("\"most\"", 80),
            ("true", 80),
            ("[60]", 80),
            ("{ a = 60 }", 80),
            ("1979-05-27", 80),
        ] {
            assert_eq!(
                load(&format!("compact_percent = {value}")),
                expected,
                "{value}"
            );
        }
        assert_eq!(load(""), DEFAULT_COMPACT_PERCENT, "an old file without it");

        let config = Config {
            compact_percent: 55,
            ..Config::default()
        };
        let saved: Config = toml::from_str(&toml::to_string_pretty(&config).unwrap()).unwrap();
        assert_eq!(saved.compact_percent, 55);
    }

    #[test]
    fn compact_percent_loads_from_the_environment() {
        for (value, expected) in [
            ("70", 70),
            ("70%", 70),
            ("0", 60),
            ("200", 60),
            ("x", 60),
            ("", 60),
        ] {
            let mut config = Config {
                compact_percent: 60,
                ..Config::default()
            };
            config.apply_vars(|key| match key {
                "CODEY_COMPACT_PERCENT" => Ok(value.to_string()),
                _ => Err(std::env::VarError::NotPresent),
            });
            assert_eq!(config.compact_percent, expected, "{value}");
        }
    }
}
