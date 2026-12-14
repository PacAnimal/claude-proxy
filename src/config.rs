use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, bail};
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default = "default_listen")]
    pub listen: String,
    pub upstream: UpstreamConfig,
    #[serde(default)]
    pub models: ModelsConfig,
    #[serde(default)]
    pub classifier: ClassifierConfig,
    #[serde(default)]
    pub goal_check: GoalCheckConfig,
    pub web_search: Option<WebSearchConfig>,
    pub judge: Option<JudgeConfig>,
    #[serde(default)]
    pub log: LogConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpstreamConfig {
    /// OpenAI-compatible base URL, e.g. `https://api.example.com/v1`
    pub base_url: String,
    /// file holding the API key; `UPSTREAM_API_KEY` in the environment wins over it
    pub api_key_file: Option<PathBuf>,
    #[serde(skip)]
    pub api_key: String,
    /// largest single message the upstream accepts, in characters
    pub max_message_chars: Option<usize>,
    /// most messages the upstream accepts in one request
    pub max_messages: Option<usize>,
    /// the context window reported when a conversation is over `max_messages`
    #[serde(default = "default_context_tokens")]
    pub context_tokens: u64,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelsConfig {
    /// model for requests no route matches; without it the client's model passes through
    pub default: Option<String>,
    #[serde(default)]
    pub routes: Vec<Route>,
    /// model for auto mode's permission classifier
    pub classifier: Option<String>,
    /// model for prompt hooks such as /goal's stop check
    pub goal_check: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Route {
    /// case-insensitive substring of the client's model name
    pub contains: String,
    pub model: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ClassifierConfig {
    /// output floor, for models whose hidden reasoning eats a small budget before any answer
    pub min_output_tokens: u32,
    pub hedge_after_seconds: f64,
    pub budget_seconds: f64,
    pub max_attempts: u32,
    pub retry_pause_seconds: f64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct GoalCheckConfig {
    /// transcript kept for a prompt hook, in characters; older messages are dropped
    pub max_chars: usize,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebSearchConfig {
    /// MCP endpoint of a search tool, called with the upstream's API key
    pub mcp_url: String,
    #[serde(default = "default_search_tool")]
    pub tool: String,
    #[serde(default = "default_search_timeout")]
    pub timeout_seconds: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JudgeConfig {
    /// tried in order; a model that refuses to review hands the call to the next
    pub models: Vec<String>,
    /// tools that only read or plan, allowed without asking the judge
    #[serde(default = "default_judge_skips")]
    pub skip_tools: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct LogConfig {
    /// directory for daily log files; without it the log goes to stderr only
    pub dir: Option<PathBuf>,
    pub keep_days: usize,
}

impl Default for ClassifierConfig {
    fn default() -> Self {
        Self { min_output_tokens: 2048, hedge_after_seconds: 20.0, budget_seconds: 55.0, max_attempts: 5, retry_pause_seconds: 1.0 }
    }
}

impl Default for GoalCheckConfig {
    fn default() -> Self {
        Self { max_chars: 800_000 }
    }
}

impl Default for LogConfig {
    fn default() -> Self {
        Self { dir: None, keep_days: 30 }
    }
}

impl ClassifierConfig {
    /// longest timing accepted, so a typo can't make a request wait for days
    const MAX_SECONDS: f64 = 3_600.0;

    fn validate(&self) -> anyhow::Result<()> {
        for (name, seconds) in
            [("hedge_after_seconds", self.hedge_after_seconds), ("budget_seconds", self.budget_seconds), ("retry_pause_seconds", self.retry_pause_seconds)]
        {
            if !(0.0..=Self::MAX_SECONDS).contains(&seconds) {
                bail!("classifier.{name} must be between 0 and {} seconds, not {seconds}", Self::MAX_SECONDS);
            }
        }
        Ok(())
    }

    #[must_use]
    pub fn hedge(&self) -> crate::hedge::Policy {
        crate::hedge::Policy {
            hedge_after: Duration::from_secs_f64(self.hedge_after_seconds),
            budget: Duration::from_secs_f64(self.budget_seconds),
            max_attempts: self.max_attempts.max(1),
            retry_pause: Duration::from_secs_f64(self.retry_pause_seconds),
        }
    }
}

fn default_listen() -> String {
    "127.0.0.1:8082".into()
}

fn default_context_tokens() -> u64 {
    1_000_000
}

fn default_search_tool() -> String {
    "search".into()
}

fn default_search_timeout() -> u64 {
    30
}

fn default_judge_skips() -> Vec<String> {
    ["Read", "Glob", "Grep", "ToolSearch", "TodoWrite", "AskUserQuestion"].map(String::from).to_vec()
}

impl Config {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let mut config: Config = toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        config.upstream.api_key = match std::env::var("UPSTREAM_API_KEY") {
            Ok(key) if !key.trim().is_empty() => key,
            _ => match &config.upstream.api_key_file {
                Some(file) => std::fs::read_to_string(resolve(path, file)).with_context(|| format!("reading {}", file.display()))?,
                None => bail!("no API key: set UPSTREAM_API_KEY or upstream.api_key_file"),
            },
        }
        .trim()
        .to_string();
        if let Some(dir) = &config.log.dir {
            config.log.dir = Some(resolve(path, dir));
        }
        config.classifier.validate()?;
        if config.judge.as_ref().is_some_and(|j| j.models.is_empty()) {
            bail!("judge.models is empty");
        }
        Ok(config)
    }
}

/// `file` relative to the config file's directory
fn resolve(config: &Path, file: &Path) -> PathBuf {
    match config.parent() {
        Some(dir) if file.is_relative() => dir.join(file),
        _ => file.to_path_buf(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_example_config_parses() {
        let config: Config = toml::from_str(include_str!("../claude-proxy.example.toml")).unwrap();
        assert_eq!(config.models.routes.len(), 2);
        assert!(config.judge.is_none() && config.web_search.is_none());
    }

    #[test]
    fn a_relative_key_file_is_read_next_to_the_config() {
        let dir = std::env::temp_dir().join(format!("claude-proxy-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("k"), "secret\n").unwrap();
        std::fs::write(dir.join("c.toml"), "[upstream]\nbase_url = \"http://x/v1\"\napi_key_file = \"k\"\n").unwrap();
        let config = Config::load(&dir.join("c.toml"));
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(config.unwrap().upstream.api_key, "secret");
    }

    #[test]
    fn classifier_timings_outside_their_range_are_refused() {
        for bad in ["-1", "nan", "1e300"] {
            let classifier: ClassifierConfig = toml::from_str(&format!("hedge_after_seconds = {bad}")).unwrap();
            assert!(classifier.validate().is_err(), "{bad}");
        }
        assert!(ClassifierConfig::default().validate().is_ok());
    }

    #[test]
    fn unknown_settings_are_refused() {
        assert!(toml::from_str::<Config>("[upstream]\nbase_url = \"x\"\nbase_ulr = \"y\"\n").is_err());
    }
}
