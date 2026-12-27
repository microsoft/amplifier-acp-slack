use anyhow::{Context, Result, ensure};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub schema: u32,
    pub id: String,
    pub label: String,
    pub revision: u64,
    pub enabled: bool,
    pub setup_complete: bool,
    pub acp: AcpConfig,
    pub slack: SlackConfig,
    #[serde(default = "mentions")]
    pub participation: String,
    #[serde(default)]
    pub attention: Attention,
    #[serde(default)]
    pub context: ContextConfig,
    #[serde(default)]
    pub media: MediaConfig,
    pub server: ServerConfig,
}
#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct MediaConfig {
    pub incoming: bool,
    pub outgoing: bool,
    pub max_files: usize,
    pub max_file_bytes: usize,
}
impl Default for MediaConfig {
    fn default() -> Self {
        Self {
            incoming: true,
            outgoing: true,
            max_files: 4,
            max_file_bytes: 2 * 1024 * 1024,
        }
    }
}
#[derive(Clone, Serialize, Deserialize, JsonSchema, Default)]
#[serde(default, deny_unknown_fields)]
pub struct ContextConfig {
    pub enabled: bool,
    pub owner_slack_user_id: String,
    /// Limit non-owner grants originating in a thread to that thread.
    pub thread_only_grants: bool,
}
fn mentions() -> String {
    "mentions".into()
}
#[derive(Clone, Serialize, Deserialize, JsonSchema, Default)]
#[serde(default, deny_unknown_fields)]
pub struct AcpConfig {
    pub command: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub secret_env: BTreeMap<String, String>,
    pub cwd: String,
    /// Operator-requested directories on the agent host, not client tool roots.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub additional_directories: Vec<String>,
    #[serde(default = "timeout")]
    pub timeout_seconds: u64,
    pub client: ClientCapabilities,
}
/// Capabilities hosted by this connector, independent of the agent implementation.
#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct ClientCapabilities {
    pub read_text_file: bool,
    pub write_text_file: bool,
    pub terminal: bool,
    pub workspace_roots: Vec<String>,
    /// Require a human decision for ACP tool permission requests.
    pub approvals_required: bool,
    /// Deprecated compatibility field; the initiating human can approve their own work.
    pub approval_users: Vec<String>,
    pub permission_timeout_seconds: u64,
    pub max_file_bytes: usize,
    pub terminal_output_bytes: usize,
    pub terminal_timeout_seconds: u64,
}
impl Default for ClientCapabilities {
    fn default() -> Self {
        Self {
            read_text_file: false,
            write_text_file: false,
            terminal: false,
            workspace_roots: vec![],
            approvals_required: true,
            approval_users: vec![],
            permission_timeout_seconds: 900,
            max_file_bytes: 1024 * 1024,
            terminal_output_bytes: 256 * 1024,
            terminal_timeout_seconds: 120,
        }
    }
}
fn timeout() -> u64 {
    300
}
#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct SlackConfig {
    /// Slack workspace (team) ID. Before setup it declares the workspace this
    /// connection is for, and an approval from any other workspace is refused.
    /// After setup it is the connected workspace.
    pub team_id: String,
    /// Optional human-readable name of that workspace, shown beside its ID.
    /// Written only when set, so earlier configuration files stay unchanged.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub workspace_name: String,
    pub app_id: String,
    pub bot_user_id: String,
    pub bot_id: String,
    pub channels: Vec<String>,
    /// Optional channel IDs (or "*" for all channels) where replies to non-huddle
    /// messages post in the main channel instead of staying inside sub-threads.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub main_channel_replies: Vec<String>,
    pub allow_dms: bool,
    pub api_base: String,
    pub loopback_test: bool,
}
impl Default for SlackConfig {
    fn default() -> Self {
        Self {
            team_id: String::new(),
            workspace_name: String::new(),
            app_id: String::new(),
            bot_user_id: String::new(),
            bot_id: String::new(),
            channels: vec![],
            main_channel_replies: vec![],
            allow_dms: true,
            api_base: "https://slack.com/api/".into(),
            loopback_test: false,
        }
    }
}
impl SlackConfig {
    /// The declared or connected workspace as people read it: "Name (T…)" or the ID.
    pub fn workspace_label(&self) -> String {
        if self.workspace_name.is_empty() {
            self.team_id.clone()
        } else {
            format!("{} ({})", self.workspace_name, self.team_id)
        }
    }
    /// True when non-huddle messages in this channel should stay in the main channel
    /// rather than replying inside sub-threads.
    pub fn replies_in_main_channel(&self, channel: &str) -> bool {
        !channel.starts_with('D')
            && self
                .main_channel_replies
                .iter()
                .any(|entry| entry == "*" || entry == channel)
    }
}
#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Attention {
    pub parallel_contexts: usize,
    pub settle_ms: u64,
    pub minimum_reply_interval_seconds: u64,
    pub max_replies_per_context_per_hour: usize,
    pub max_replies_per_agent_per_hour: usize,
    pub max_decisions_per_agent_per_hour: usize,
    /// Deprecated compatibility data; peer replies use the common delivery pacing.
    pub max_bot_replies_without_human: usize,
    /// Deprecated compatibility data; no longer delays peer replies.
    pub bot_exchange_cooldown_seconds: u64,
}
impl Default for Attention {
    fn default() -> Self {
        Self {
            parallel_contexts: 2,
            settle_ms: 1500,
            minimum_reply_interval_seconds: 3,
            max_replies_per_context_per_hour: 30,
            max_replies_per_agent_per_hour: 120,
            max_decisions_per_agent_per_hour: 240,
            max_bot_replies_without_human: 3,
            bot_exchange_cooldown_seconds: 0,
        }
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AuthMode {
    #[default]
    Pam,
    LocalPassword,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WebTransport {
    #[default]
    Https,
    LocalHttp,
}
#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    #[serde(default)]
    pub auth_mode: AuthMode,
    #[serde(default)]
    pub web_transport: WebTransport,
    pub bind: String,
    pub port: u16,
    pub owner: String,
    pub pam_service: String,
    pub public_url: Option<String>,
    #[serde(default)]
    pub embed_origins: Vec<String>,
}
impl ServerConfig {
    /// True for a native single-user installation bound strictly to 127.0.0.1
    /// with local-password sign-in (either local HTTP or auto-provisioned local TLS).
    pub fn is_native_loopback(&self) -> bool {
        self.auth_mode == AuthMode::LocalPassword && self.bind == "127.0.0.1"
    }
}
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Secrets {
    pub app_token: String,
    pub bot_token: String,
}

impl Config {
    pub fn new(label: String, owner: String) -> Self {
        Self {
            schema: 1,
            id: uuid::Uuid::new_v4().to_string(),
            label,
            revision: 1,
            enabled: false,
            setup_complete: false,
            acp: AcpConfig {
                timeout_seconds: 300,
                ..Default::default()
            },
            slack: SlackConfig::default(),
            participation: mentions(),
            attention: Attention::default(),
            context: ContextConfig::default(),
            media: MediaConfig::default(),
            server: ServerConfig {
                auth_mode: AuthMode::Pam,
                web_transport: WebTransport::Https,
                bind: "127.0.0.1".into(),
                port: 0,
                owner,
                pam_service: "acp-slack-adapter".into(),
                public_url: None,
                embed_origins: vec![],
            },
        }
    }
    pub fn load(home: &Path) -> Result<Self> {
        let c: Self = serde_json::from_slice(&std::fs::read(home.join("adapter.json"))?)?;
        c.validate()?;
        Ok(c)
    }
    pub fn save(&self, home: &Path) -> Result<()> {
        self.validate()?;
        private_write(
            &home.join("adapter.json"),
            &serde_json::to_vec_pretty(self)?,
        )
    }
    pub fn validate(&self) -> Result<()> {
        ensure!(self.schema == 1, "Unsupported configuration schema");
        ensure!(
            (1..=crate::media::MAX_FILES).contains(&self.media.max_files)
                && (1..=2 * 1024 * 1024).contains(&self.media.max_file_bytes),
            "Media limits: 1–8 files, up to 2 MiB each"
        );
        ensure!(
            uuid::Uuid::parse_str(&self.id).is_ok(),
            "Invalid adapter id"
        );
        ensure!(
            !self.label.trim().is_empty() && self.label.len() <= 200,
            "Choose a connection name (1–200 characters)"
        );
        ensure!(
            ["mentions", "ambient"].contains(&self.participation.as_str()),
            "Participation must be mentions or ambient"
        );
        ensure!(
            self.slack.main_channel_replies.len() <= 64
                && self.slack.main_channel_replies.iter().all(|entry| {
                    entry == "*"
                        || ((entry.starts_with('C') || entry.starts_with('G'))
                            && entry.len() <= 80
                            && entry.chars().all(|ch| ch.is_ascii_alphanumeric()))
                }),
            "main_channel_replies entries must be '*' or Slack channel IDs (max 64)"
        );
        ensure!(
            self.context.owner_slack_user_id.is_empty()
                || (self.context.owner_slack_user_id.starts_with('U')
                    && self.context.owner_slack_user_id.len() <= 80
                    && self
                        .context
                        .owner_slack_user_id
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric())),
            "Owner identity must be a Slack user ID"
        );
        if self.context.enabled {
            ensure!(
                self.server.public_url.is_some() || self.server.is_native_loopback(),
                "Conversation context requires the connector's reachable HTTPS address"
            );
        }
        ensure!(
            (1..=8).contains(&self.attention.parallel_contexts),
            "Parallel conversations must be 1–8"
        );
        ensure!(
            self.attention.settle_ms <= 30000
                && self.attention.minimum_reply_interval_seconds <= 3600,
            "Invalid attention timing"
        );
        ensure!(
            (1..=10000).contains(&self.attention.max_decisions_per_agent_per_hour)
                && (1..=10000).contains(&self.attention.max_replies_per_agent_per_hour)
                && (1..=10000).contains(&self.attention.max_replies_per_context_per_hour),
            "Invalid attention budget"
        );
        ensure!(
            (1..=3600).contains(&self.acp.timeout_seconds),
            "ACP timeout must be 1–3600 seconds"
        );
        let client = &self.acp.client;
        ensure!(
            self.acp.additional_directories.len() <= 16
                && self.acp.additional_directories.iter().all(|p| {
                    let path = Path::new(p);
                    path.is_absolute()
                        && p.len() <= 4096
                        && !p.chars().any(char::is_control)
                        && path
                            .components()
                            .any(|c| matches!(c, std::path::Component::Normal(_)))
                        && !path.components().any(|c| {
                            matches!(
                                c,
                                std::path::Component::ParentDir | std::path::Component::CurDir
                            )
                        })
                }),
            "ACP additional directories must be at most 16 explicit absolute folders (up to 4096 bytes each), without control characters, traversal, or filesystem roots"
        );
        ensure!(
            client.workspace_roots.len() <= 16
                && client
                    .workspace_roots
                    .iter()
                    .all(|p| Path::new(p).is_absolute()
                        && p.len() <= 4096
                        && p != "/"
                        && !p.contains('\0')),
            "Client workspace roots must be explicit absolute folders, never the filesystem root"
        );
        ensure!(
            !(client.read_text_file || client.write_text_file || client.terminal)
                || !client.workspace_roots.is_empty(),
            "Choose local workspace roots before enabling client tools"
        );
        ensure!(
            client.approval_users.len() <= 100
                && client.approval_users.iter().all(|u| u.starts_with('U')
                    && u.len() <= 80
                    && u.chars().all(|c| c.is_ascii_alphanumeric())),
            "Permission approvers must be Slack member IDs"
        );
        ensure!(
            (1..=86400).contains(&client.permission_timeout_seconds)
                && (1..=3600).contains(&client.terminal_timeout_seconds)
                && (1..=4 * 1024 * 1024).contains(&client.max_file_bytes)
                && (1..=1024 * 1024).contains(&client.terminal_output_bytes),
            "Invalid client tool limits"
        );
        ensure!(
            self.acp.command.len() <= 4096
                && self.acp.args.len() <= 128
                && self.acp.args.iter().all(|s| s.len() <= 16384),
            "ACP command too large"
        );
        ensure!(
            self.acp.env.len() <= 128 && self.acp.secret_env.len() <= 128,
            "Too many environment settings"
        );
        for (key, value) in self.acp.env.iter().chain(self.acp.secret_env.iter()) {
            ensure!(
                !key.is_empty()
                    && key.len() <= 200
                    && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                    && !value.contains('\0'),
                "Invalid environment entry"
            );
        }
        for (key, value) in &self.acp.env {
            ensure!(
                !sensitive_name(key) && !looks_secret(value),
                "Use a secret reference for credentials; do not put them in environment settings"
            );
        }
        for arg in &self.acp.args {
            ensure!(
                !looks_secret(arg),
                "Credentials must not be embedded in command arguments"
            );
        }
        for name in self.acp.secret_env.values() {
            ensure!(
                valid_secret_name(name)
                    && !["control-token", "local-password", "first-account"]
                        .contains(&name.as_str()),
                "Invalid or reserved secret reference"
            );
        }
        ensure!(
            self.slack.workspace_name.len() <= 200
                && !self.slack.workspace_name.chars().any(char::is_control),
            "A workspace name is plain text of at most 200 characters"
        );
        ensure!(
            self.slack.workspace_name.is_empty() || !self.slack.team_id.is_empty(),
            "A workspace name needs the workspace ID it describes"
        );
        ensure!(
            self.slack.channels.len() <= 500
                && self
                    .slack
                    .channels
                    .iter()
                    .all(|s| !s.is_empty() && s.len() < 100),
            "Invalid channel list"
        );
        if self.slack.loopback_test {
            let u = reqwest::Url::parse(&self.slack.api_base)?;
            ensure!(
                u.scheme() == "http"
                    && matches!(u.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
                    && u.username().is_empty()
                    && u.password().is_none(),
                "Test transport must stay on loopback"
            );
        } else {
            ensure!(
                self.slack.api_base == "https://slack.com/api/",
                "Production transport must use Slack's API"
            );
        }
        self.server
            .bind
            .parse::<std::net::IpAddr>()
            .context("Bind must be an IP address")?;
        ensure!(
            !self.server.owner.is_empty() && self.server.owner.len() < 128,
            "An installation owner is required"
        );
        ensure!(
            valid_secret_name(&self.server.pam_service),
            "Invalid PAM service name"
        );
        if self.server.web_transport == WebTransport::LocalHttp {
            ensure!(
                self.server.bind == "127.0.0.1" && self.server.auth_mode == AuthMode::LocalPassword,
                "Local HTTP requires local-password sign-in and the 127.0.0.1 loopback address"
            );
            ensure!(
                self.server.embed_origins.is_empty(),
                "Local HTTP cannot be embedded by other origins"
            );
            if let Some(origin) = &self.server.public_url {
                ensure!(
                    self.server.port > 0
                        && origin.trim_end_matches('/')
                            == format!("http://127.0.0.1:{}", self.server.port),
                    "Local HTTP must use this installation's exact loopback origin"
                );
            }
        } else if self.server.is_native_loopback() {
            ensure!(
                self.server.embed_origins.is_empty(),
                "Native local TLS cannot be embedded by other origins"
            );
            if let Some(origin) = &self.server.public_url {
                ensure!(
                    self.server.port > 0
                        && origin.trim_end_matches('/')
                            == format!("https://127.0.0.1:{}", self.server.port),
                    "Native local TLS must use this installation's exact loopback HTTPS origin"
                );
            }
        }
        for origin in self.server.embed_origins.iter().chain(
            self.server
                .public_url
                .iter()
                .filter(|_| self.server.web_transport == WebTransport::Https),
        ) {
            let u = reqwest::Url::parse(origin)?;
            ensure!(
                u.scheme() == "https"
                    && u.host_str().is_some()
                    && u.username().is_empty()
                    && u.password().is_none()
                    && u.query().is_none()
                    && u.fragment().is_none()
                    && u.path() == "/",
                "Use an HTTPS origin, without credentials or a path"
            );
        }
        Ok(())
    }
    pub fn validate_ready(&self) -> Result<()> {
        self.validate()?;
        ensure!(
            !self.acp.command.trim().is_empty(),
            "Connect an ACP agent first"
        );
        ensure!(
            Path::new(&self.acp.cwd).is_absolute(),
            "The agent working directory must be absolute (on the agent host)"
        );
        ensure!(
            !self.slack.team_id.is_empty()
                && !self.slack.app_id.is_empty()
                && !self.slack.bot_user_id.is_empty()
                && !self.slack.bot_id.is_empty(),
            "Connect a Slack app first"
        );
        Ok(())
    }
    pub fn secrets(&self, home: &Path) -> Result<Secrets> {
        let path = home.join("secrets/slack.json");
        check_private(&path)?;
        let s: Secrets = serde_json::from_slice(&std::fs::read(path)?)?;
        if self.slack.loopback_test {
            ensure!(
                s.app_token.starts_with("test-") && s.bot_token.starts_with("test-"),
                "Real credentials cannot be used with the test transport"
            );
        } else {
            ensure!(
                s.app_token.starts_with("xapp-") && s.bot_token.starts_with("xoxb-"),
                "Supply an app token and a bot token"
            );
        }
        Ok(s)
    }
    pub fn allows(&self, channel: &str, channel_type: &str) -> bool {
        let dm = channel_type == "im" || channel.starts_with('D');
        (!dm || self.slack.allow_dms)
            && (self.slack.channels.is_empty() || self.slack.channels.iter().any(|s| s == channel))
    }
    pub fn should_wake(&self, channel: &str, text: &str) -> bool {
        self.participation == "ambient"
            || (channel.starts_with('D') && self.slack.allow_dms)
            || text.contains(&format!("<@{}>", self.slack.bot_user_id))
    }
}
/// Slack workspace IDs start with T; an Enterprise Grid organization's starts with E.
pub fn valid_workspace_id(s: &str) -> bool {
    (3..=32).contains(&s.len())
        && s.starts_with(['T', 'E'])
        && s.chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
}
pub const WORKSPACE_ID_HELP: &str = "Use the Slack workspace ID, such as T0EXAMPLE1. Open the workspace in a browser: the ID follows /client/ in its address";
pub fn valid_secret_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}
pub fn sensitive_name(s: &str) -> bool {
    let s = s.to_ascii_lowercase();
    [
        "token",
        "password",
        "secret",
        "api_key",
        "apikey",
        "authorization",
    ]
    .iter()
    .any(|k| s.contains(k))
}
pub fn looks_secret(s: &str) -> bool {
    ["xoxb-", "xapp-", "xoxp-", "sk-proj-", "sk-ant-"]
        .iter()
        .any(|p| s.contains(p))
}
pub fn private_dir(path: &Path) -> Result<()> {
    amplifier_native_platform::private_dir(path)
}
pub fn private_write(path: &Path, bytes: &[u8]) -> Result<()> {
    amplifier_native_platform::private_write(path, bytes)
}
pub fn check_private(_path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            std::fs::metadata(_path)?.permissions().mode() & 0o077 == 0,
            "Credential file permissions must be private (600)"
        );
    }
    Ok(())
}
pub fn local_path(home: &Path, s: &str) -> PathBuf {
    PathBuf::from(s.replace("${ADAPTER_HOME}", &home.to_string_lossy()))
}

#[cfg(test)]
mod additional_directory_tests {
    use super::*;

    #[test]
    fn old_config_defaults_and_empty_serialization_remain_backward_compatible() {
        // Match the old deny_unknown_fields ACP parser, not the new configuration.
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct LegacyAcp {
            command: Value,
            args: Value,
            env: Value,
            secret_env: Value,
            cwd: Value,
            timeout_seconds: Value,
            client: Value,
        }
        use serde_json::{Value, json};
        let c = Config::new("fixture".into(), "owner".into());
        let serialized = serde_json::to_value(&c).unwrap();
        assert!(serialized["acp"].get("additional_directories").is_none());
        let old: LegacyAcp = serde_json::from_value(serialized["acp"].clone()).unwrap();
        assert_eq!(old.command, "");
        assert_eq!(old.args, json!([]));
        assert_eq!(old.env, json!({}));
        assert_eq!(old.secret_env, json!({}));
        assert_eq!(old.cwd, "");
        assert_eq!(old.timeout_seconds, 300);
        assert!(old.client.is_object());
        let loaded: Config = serde_json::from_value(serialized).unwrap();
        assert!(loaded.acp.additional_directories.is_empty());
        let schema = serde_json::to_value(schemars::schema_for!(AcpConfig)).unwrap();
        assert!(!schema["required"].as_array().is_some_and(|required| {
            required
                .iter()
                .any(|field| field == "additional_directories")
        }));
        assert!(schema["properties"]["additional_directories"].is_object());
    }

    #[test]
    fn directory_validation_is_bounded_and_lexical_not_a_local_filesystem_check() {
        let mut c = Config::new("fixture".into(), "owner".into());
        let temp = tempfile::tempdir().unwrap();
        let absent = temp
            .path()
            .join("not-created")
            .to_string_lossy()
            .into_owned();
        c.acp.additional_directories = vec![absent.clone(); 16];
        c.validate().unwrap();
        c.acp.additional_directories.push(absent.clone());
        assert!(c.validate().is_err());
        let root = if cfg!(windows) { r"C:\" } else { "/" };
        for invalid in [
            "".into(),
            "relative/path".into(),
            "~/project".into(),
            root.into(),
            format!("{root}.."),
            format!("{absent}/.."),
            format!("{absent}\0bad"),
            format!("{absent}\nline"),
            format!("{root}{}", "a".repeat(4096)),
        ] {
            c.acp.additional_directories = vec![invalid.clone()];
            assert!(c.validate().is_err(), "accepted {invalid:?}");
        }
        for malformed in [
            serde_json::Value::Null,
            serde_json::json!([null]),
            serde_json::json!([1]),
            serde_json::json!("path"),
        ] {
            let mut value = serde_json::to_value(&c).unwrap();
            value["acp"]["additional_directories"] = malformed;
            assert!(serde_json::from_value::<Config>(value).is_err());
        }
        c.acp.additional_directories = vec![absent.clone()];
        let roundtrip: Config = serde_json::from_value(serde_json::to_value(&c).unwrap()).unwrap();
        assert_eq!(roundtrip.acp.additional_directories, vec![absent]);
        assert!(!temp.path().join("not-created").exists());
    }
}
