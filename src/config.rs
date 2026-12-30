//! Profile paths and the document port. The CLI and the daemon share one resolution
//! so a command and the `keel serve` it starts cannot point at different files.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::db::{Error, Result};

const DEFAULT_PROFILE: &str = "default";
const DEFAULT_PORT: u16 = 7431;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IntakeSource {
    pub name: String,
    /// At least 60 seconds. The sweep checks more often than this.
    pub every: Duration,
    /// `keel:<name>` or `<name>`. `<name>` is a directory under `plugin/skills` or `config_dir/skills`.
    pub skill: String,
    /// Worker for items filed with `--source <name>`. `None` uses `default_adapter`.
    pub adapter: Option<String>,
    /// When true, an inbox item from this source is claimed for `plan`.
    pub auto_plan: bool,
    /// Longest one run may take before its session is closed. At least 60 seconds,
    /// 45 minutes when the key is omitted. The run's checkpoint is still saved.
    pub timeout: Duration,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    pub profile: String,
    pub port: u16,
    pub data_dir: PathBuf,
    /// Parent of `worktrees/` and `scratch/`. Defaults to `data_dir`.
    /// A checkout that already exists under `data_dir/worktrees` stays there.
    pub work_root: PathBuf,
    pub runtime_dir: PathBuf,
    pub socket_path: PathBuf,
    pub lock_path: PathBuf,
    pub db_path: PathBuf,
    pub docs_dir: PathBuf,
    pub publish_root: PathBuf,
    /// `~/.config/keel`. A skill file here replaces the copy that ships with Keel.
    pub config_dir: PathBuf,
    /// Enabled `[intake.<name>]` blocks. Empty means no triage runs.
    pub intakes: Vec<IntakeSource>,
    /// Set on every `[intake.<name>]` that names an adapter, including disabled ones.
    /// Keyed by the block name, which is the item source.
    pub source_adapters: BTreeMap<String, String>,
    /// Sources whose inbox items start `plan` on their own. Includes a disabled
    /// block, so turning scheduling off does not leave those cards in the inbox.
    pub auto_plan: BTreeSet<String>,
    /// Used by `keel add` when the flag and the source block are both unset.
    /// `None` leaves the column on Grok.
    pub default_adapter: Option<String>,
    /// Tag for a new card when the request omits one. Already normalized, with
    /// no leading `#`. `None` stores no tag. A tag cleared on a card stays cleared.
    pub project: Option<String>,
    /// One action on a card, when it should not use that card's worker.
    /// Keys are `file`, `plan`, `revise`, `implement`, `review`, `resolve`,
    /// `resolve_review`, `prepare`, and `apply`.
    pub adapters: BTreeMap<String, String>,
    /// Set only when `[notify.teams]` is enabled and names an outbox.
    pub teams: Option<TeamsNotify>,
    /// Skill that opens a draft pull request after the local merge.
    /// `None` keeps the Rust `gh pr create` path.
    pub pr_skill: Option<String>,
    /// `org` or `org/repo` to a skill. A repo key wins over the org, and both
    /// win over `pr_skill`.
    pub pr_skills: BTreeMap<String, String>,
    /// Unix socket the orchestrator MCP process uses to ask the TUI to confirm
    /// a write proposal. `None` derives the default under the runtime dir.
    pub chat_bridge: Option<PathBuf>,
    /// TUI chat backend. `claude` or `grok`.
    pub chat_adapter: String,
    /// Optional model id passed to the chat backend (`--model`).
    pub chat_model: Option<String>,
    /// Let the orchestrator read personal calendar entries.
    pub orchestrator_calendar: bool,
    /// Skill names whose `SKILL.md` is appended to the chat system prompt.
    pub chat_skills: Vec<String>,
    /// Optional remote TCP/OTA settings (`[remote]`).
    pub remote: RemoteConfig,
    /// `[ops] one_click_envs`: ops plans whose `env` is listed here are approved
    /// by the daemon. The person approves the dry run once; apply, verify, and
    /// the approved drafts follow. Empty keeps every ops card manual.
    pub one_click_envs: BTreeSet<String>,
    /// Hosted artifact bundles and the dedicated artifact HTTP listener.
    pub artifacts: ArtifactsConfig,
    /// Host-side firmware targets exposed over wire v8.
    pub firmware: FirmwareConfig,
    /// Client-side remote TUI / flash / serial defaults.
    pub client: ClientConfig,
    /// Client-side TUI presentation settings.
    pub tui: TuiConfig,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FirmwareTarget {
    pub profile: String,
    pub app: PathBuf,
    pub sdk_dir: Option<PathBuf>,
    pub default_layout: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct FirmwareConfig {
    pub default_target: Option<String>,
    pub targets: BTreeMap<String, FirmwareTarget>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientConfig {
    pub wire: Option<String>,
    pub token: Option<String>,
    pub token_file: Option<PathBuf>,
    pub serial_port: Option<String>,
    pub baud: Option<u32>,
    pub monitor_baud: Option<u32>,
    pub esptool: Option<String>,
    pub target: Option<String>,
    pub reopen_monitor: bool,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            wire: None,
            token: None,
            token_file: None,
            serial_port: None,
            baud: Some(460800),
            monitor_baud: Some(115200),
            esptool: None,
            target: None,
            reopen_monitor: true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeasonalMode {
    Auto,
    On,
    Off,
}

impl Default for SeasonalMode {
    fn default() -> Self {
        Self::Auto
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum TuiStart {
    #[default]
    Home,
    Board,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TuiConfig {
    pub start: TuiStart,
    pub seasonal: SeasonalMode,
    pub seasonal_motion: bool,
}

impl Default for TuiConfig {
    fn default() -> Self {
        Self {
            start: TuiStart::Home,
            seasonal: SeasonalMode::Auto,
            seasonal_motion: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArtifactsConfig {
    pub enabled: bool,
    pub dir: Option<PathBuf>,
    pub bind: Option<String>,
    pub public_base: Option<String>,
    pub max_file_bytes: u64,
    pub max_artifact_bytes: u64,
    pub max_files: usize,
}

impl Default for ArtifactsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            dir: None,
            bind: None,
            public_base: None,
            max_file_bytes: 25 * 1024 * 1024,
            max_artifact_bytes: 50 * 1024 * 1024,
            max_files: 500,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct RemoteConfig {
    pub enabled: bool,
    pub wire_bind: Option<String>,
    pub token: Option<String>,
    pub host_name: Option<String>,
    pub pair_wire: Option<String>,
    pub pair_ota: Option<String>,
    pub apk: Option<PathBuf>,
    pub apk_version_code: Option<i64>,
    pub apk_version_name: Option<String>,
}

pub(crate) fn default_chat_bridge(runtime_dir: &Path) -> PathBuf {
    runtime_dir.join("keel-chat.sock")
}

/// One directory of JSON files. A flow outside Keel posts each new file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TeamsNotify {
    pub enabled: bool,
    pub outbox: PathBuf,
    /// How long a queued file may sit before the card says to check the flow.
    pub stuck_after: Duration,
}

impl Config {
    pub fn card_url(&self, id: &str) -> String {
        format!("http://127.0.0.1:{}/i/{id}/card", self.port)
    }

    pub fn plan_url(&self, id: &str) -> String {
        format!("http://127.0.0.1:{}/i/{id}/plan", self.port)
    }

    pub fn review_url(&self, item_id: &str, job_id: &str) -> String {
        format!(
            "http://127.0.0.1:{}/i/{item_id}/jobs/{job_id}/review",
            self.port
        )
    }

    pub fn plan_rev_url(&self, id: &str, rev: i64) -> String {
        format!("http://127.0.0.1:{}/i/{id}/plan/r/{rev}", self.port)
    }

    pub fn origin(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    pub fn board_url(&self) -> String {
        format!("{}/board", self.origin())
    }

    /// `--adapter` wins, then the intake block of the same name, then `default_adapter`.
    pub fn item_adapter(&self, source: &str, explicit: Option<&str>) -> Result<Option<String>> {
        if let Some(adapter) = explicit {
            return Ok(Some(parse_worker_adapter(adapter)?));
        }
        if let Some(adapter) = self.source_adapters.get(source) {
            return Ok(Some(adapter.clone()));
        }
        Ok(self.default_adapter.clone())
    }

    /// The card's worker, unless `[adapters]` names this action.
    pub fn action_adapter<'a>(&'a self, card: &'a str, action: &str) -> &'a str {
        self.adapters
            .get(action)
            .map(String::as_str)
            .unwrap_or(card)
    }

    /// The pull-request skill for this origin, if one is configured.
    /// `slug` is `org/repo`. A repo entry wins, then the org, then `pr_skill`.
    pub fn pr_skill_for(&self, slug: Option<&str>) -> Option<&str> {
        if let Some(slug) = slug {
            if let Some(skill) = self.pr_skills.get(slug) {
                return Some(skill.as_str());
            }
            if let Some(org) = slug.split('/').next() {
                if let Some(skill) = self.pr_skills.get(org) {
                    return Some(skill.as_str());
                }
            }
        }
        self.pr_skill.as_deref()
    }
}

/// Values that override `config.toml`. Empty optional fields mean "not set".
struct Spec {
    home: PathBuf,
    xdg_data_home: Option<PathBuf>,
    xdg_runtime_dir: Option<PathBuf>,
    xdg_config_home: Option<PathBuf>,
    /// `KEEL_CONFIG`. When set, the file must exist.
    config_path: Option<PathBuf>,
    profile: Option<String>,
    port: Option<String>,
    publish_root: Option<PathBuf>,
}

pub fn load() -> Result<Config> {
    let home = env_path("HOME").ok_or_else(|| Error::Invalid("HOME is not set".into()))?;
    let spec = Spec {
        home,
        xdg_data_home: env_path("XDG_DATA_HOME"),
        xdg_runtime_dir: env_path("XDG_RUNTIME_DIR"),
        xdg_config_home: env_path("XDG_CONFIG_HOME"),
        config_path: env_path("KEEL_CONFIG"),
        profile: env_string("KEEL_PROFILE"),
        port: env_string("KEEL_PORT"),
        publish_root: env_path("KEEL_PUBLISH_ROOT"),
    };
    resolve(spec)
}

fn resolve(spec: Spec) -> Result<Config> {
    let file_path = match &spec.config_path {
        Some(path) => Some(path.clone()),
        None => Some(default_config_path(&spec)),
    };
    let mut profile = DEFAULT_PROFILE.to_string();
    let mut port = DEFAULT_PORT;
    let mut publish_root = spec.home.join("agent-artifacts/local/artifacts");
    let mut intakes = Vec::new();
    let mut source_adapters = BTreeMap::new();
    let mut auto_plan = BTreeSet::new();
    let mut default_adapter = None;
    let mut project = None;
    let mut adapters = BTreeMap::new();
    let mut pr_skill = None;
    let mut pr_skills = BTreeMap::new();
    let mut chat_adapter = "claude".to_string();
    let mut chat_model = None;
    let mut orchestrator_calendar = false;
    let mut chat_skills: Vec<String> = Vec::new();
    let mut remote = RemoteConfig::default();
    let mut one_click_envs = BTreeSet::new();
    let mut artifacts = ArtifactsConfig::default();
    let mut firmware = FirmwareConfig::default();
    let mut client = ClientConfig::default();
    let mut tui = TuiConfig::default();
    let mut work_root_raw = None;
    let mut teams_raw = None;
    if let Some(path) = file_path {
        let explicit = spec.config_path.is_some();
        match fs::read_to_string(&path) {
            Ok(text) => {
                let parsed = parse_config(&text)
                    .map_err(|err| Error::Invalid(format!("{}: {err}", path.display())))?;
                if let Some(value) = parsed.keys.get("profile") {
                    profile = value.clone();
                }
                if let Some(value) = parsed.keys.get("port") {
                    port = parse_port(value)?;
                }
                if let Some(value) = parsed.keys.get("publish_root") {
                    publish_root = PathBuf::from(value);
                }
                if let Some(value) = parsed.keys.get("default_adapter") {
                    default_adapter = Some(parse_worker_adapter(value)?);
                }
                if let Some(value) = parsed.keys.get("project") {
                    project = crate::state::normalize_project(value)?;
                }
                if let Some(value) = parsed.keys.get("work_root") {
                    work_root_raw = Some(value.clone());
                }
                intakes = parsed.intakes;
                source_adapters = parsed.source_adapters;
                auto_plan = parsed.auto_plan;
                adapters = parsed.adapters;
                pr_skill = parsed.pr_skill;
                pr_skills = parsed.pr_skills;
                for key in parsed.orchestrator.keys() {
                    if key != "adapter"
                        && key != "model"
                        && key != "calendar_read"
                        && key != "skills"
                    {
                        return Err(Error::Invalid(format!("unknown orchestrator.{key}")));
                    }
                }
                if let Some(value) = parsed.orchestrator.get("adapter") {
                    chat_adapter = parse_worker_adapter(value)
                        .map_err(|err| Error::Invalid(format!("orchestrator.adapter: {err}")))?;
                }
                if let Some(value) = parsed.orchestrator.get("model") {
                    let value = value.trim();
                    if value.is_empty()
                        || value.len() > 128
                        || !value
                            .chars()
                            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | ':'))
                    {
                        return Err(Error::Invalid(format!(
                            "orchestrator.model {value:?} is not a model id"
                        )));
                    }
                    chat_model = Some(value.to_string());
                }
                if let Some(value) = parsed.orchestrator.get("calendar_read") {
                    orchestrator_calendar = match value.as_str() {
                        "true" => true,
                        "false" => false,
                        _ => {
                            return Err(Error::Invalid(
                                "orchestrator.calendar_read must be true or false".into(),
                            ))
                        }
                    };
                }
                if let Some(value) = parsed.orchestrator.get("skills") {
                    chat_skills = value
                        .split(',')
                        .map(str::trim)
                        .filter(|name| !name.is_empty())
                        .map(|name| {
                            crate::intake::skill_id(name).map_err(|err| {
                                Error::Invalid(format!("orchestrator skills: {err}"))
                            })
                        })
                        .collect::<Result<Vec<_>>>()?;
                    chat_skills.sort();
                    chat_skills.dedup();
                }
                for (key, value) in &parsed.ops {
                    if key != "one_click_envs" {
                        return Err(Error::Invalid(format!("unknown ops.{key}")));
                    }
                    one_click_envs = parse_envs(value)?;
                }
                for key in parsed.artifacts.keys() {
                    if !matches!(
                        key.as_str(),
                        "enabled"
                            | "dir"
                            | "bind"
                            | "public_base"
                            | "max_file_mb"
                            | "max_artifact_mb"
                            | "max_files"
                    ) {
                        return Err(Error::Invalid(format!("unknown artifacts.{key}")));
                    }
                }
                if let Some(value) = parsed.artifacts.get("enabled") {
                    artifacts.enabled = match value.as_str() {
                        "true" => true,
                        "false" => false,
                        _ => return Err(Error::Invalid("artifacts.enabled must be true or false".into())),
                    };
                }
                if let Some(value) = parsed.artifacts.get("dir") {
                    artifacts.dir = Some(PathBuf::from(value));
                }
                if let Some(value) = parsed.artifacts.get("bind") {
                    artifacts.bind = if value.trim().is_empty() {
                        None
                    } else {
                        Some(value.trim().to_string())
                    };
                }
                if let Some(value) = parsed.artifacts.get("public_base") {
                    let base = value.trim().trim_end_matches('/').to_string();
                    if !(base.starts_with("http://") || base.starts_with("https://")) {
                        return Err(Error::Invalid("artifacts.public_base must be an http(s) URL".into()));
                    }
                    artifacts.public_base = Some(base);
                }
                if let Some(value) = parsed.artifacts.get("max_file_mb") {
                    let mb: u64 = value
                        .parse()
                        .map_err(|_| Error::Invalid("artifacts.max_file_mb is not a number".into()))?;
                    if !(1..=2048).contains(&mb) {
                        return Err(Error::Invalid("artifacts.max_file_mb must be 1..2048".into()));
                    }
                    artifacts.max_file_bytes = mb * 1024 * 1024;
                }
                if let Some(value) = parsed.artifacts.get("max_artifact_mb") {
                    let mb: u64 = value
                        .parse()
                        .map_err(|_| Error::Invalid("artifacts.max_artifact_mb is not a number".into()))?;
                    if !(1..=4096).contains(&mb) {
                        return Err(Error::Invalid("artifacts.max_artifact_mb must be 1..4096".into()));
                    }
                    artifacts.max_artifact_bytes = mb * 1024 * 1024;
                }
                if let Some(value) = parsed.artifacts.get("max_files") {
                    let count: usize = value
                        .parse()
                        .map_err(|_| Error::Invalid("artifacts.max_files is not a number".into()))?;
                    if !(1..=10000).contains(&count) {
                        return Err(Error::Invalid("artifacts.max_files must be 1..10000".into()));
                    }
                    artifacts.max_files = count;
                }
                for key in parsed.firmware.keys() {
                    if key != "default_target" {
                        return Err(Error::Invalid(format!("unknown firmware.{key}")));
                    }
                }
                firmware.default_target = parsed.firmware.get("default_target").cloned();
                for (name, table) in &parsed.firmware_targets {
                    let mut profile = None;
                    let mut app = None;
                    let mut sdk_dir = None;
                    let mut default_layout = "app".to_string();
                    for (key, value) in table {
                        match key.as_str() {
                            "profile" => profile = Some(value.clone()),
                            "app" => app = Some(PathBuf::from(value)),
                            "sdk_dir" => sdk_dir = Some(PathBuf::from(value)),
                            "default_layout" => default_layout = value.clone(),
                            other => {
                                return Err(Error::Invalid(format!(
                                    "unknown firmware.{name}.{other}"
                                )))
                            }
                        }
                    }
                    let profile = profile.ok_or_else(|| {
                        Error::Invalid(format!("firmware.{name}.profile is required"))
                    })?;
                    if !crate::flash::profile::profile_exists(&profile) {
                        return Err(Error::Invalid(format!(
                            "firmware.{name}.profile {profile:?} is unknown"
                        )));
                    }
                    let app = app.ok_or_else(|| {
                        Error::Invalid(format!("firmware.{name}.app is required"))
                    })?;
                    if default_layout.trim().is_empty() {
                        return Err(Error::Invalid(format!(
                            "firmware.{name}.default_layout is empty"
                        )));
                    }
                    if let Some(prof) = crate::flash::profile::profile(&profile) {
                        if !prof.layouts.contains_key(default_layout.as_str()) {
                            return Err(Error::Invalid(format!(
                                "firmware.{name}.default_layout {default_layout:?} is not in profile {profile}"
                            )));
                        }
                    }
                    firmware.targets.insert(
                        name.clone(),
                        FirmwareTarget {
                            profile,
                            app,
                            sdk_dir,
                            default_layout,
                        },
                    );
                }
                for key in parsed.client.keys() {
                    if !matches!(
                        key.as_str(),
                        "wire"
                            | "token"
                            | "token_file"
                            | "serial_port"
                            | "baud"
                            | "monitor_baud"
                            | "esptool"
                            | "target"
                            | "reopen_monitor"
                    ) {
                        return Err(Error::Invalid(format!("unknown client.{key}")));
                    }
                }
                if let Some(value) = parsed.client.get("wire") {
                    validate_client_wire(value)?;
                    client.wire = Some(value.trim().trim_end_matches('/').to_string());
                }
                client.token = parsed.client.get("token").cloned();
                client.token_file = parsed.client.get("token_file").cloned().map(PathBuf::from);
                client.serial_port = parsed.client.get("serial_port").cloned();
                if let Some(value) = parsed.client.get("baud") {
                    let baud: u32 = value
                        .parse()
                        .map_err(|_| Error::Invalid("client.baud is not a number".into()))?;
                    if !matches!(baud, 115200 | 460800 | 921600) {
                        return Err(Error::Invalid("client.baud must be 115200, 460800, or 921600".into()));
                    }
                    client.baud = Some(baud);
                }
                if let Some(value) = parsed.client.get("monitor_baud") {
                    let baud: u32 = value
                        .parse()
                        .map_err(|_| Error::Invalid("client.monitor_baud is not a number".into()))?;
                    if !matches!(baud, 9600 | 57600 | 74880 | 115200 | 460800 | 921600) {
                        return Err(Error::Invalid("client.monitor_baud is not a supported baud".into()));
                    }
                    client.monitor_baud = Some(baud);
                }
                client.esptool = parsed.client.get("esptool").cloned();
                client.target = parsed.client.get("target").cloned();
                if let Some(value) = parsed.client.get("reopen_monitor") {
                    client.reopen_monitor = match value.as_str() {
                        "true" => true,
                        "false" => false,
                        _ => return Err(Error::Invalid("client.reopen_monitor must be true or false".into())),
                    };
                }
                for key in parsed.tui.keys() {
                    if !matches!(key.as_str(), "start" | "seasonal" | "seasonal_motion") {
                        return Err(Error::Invalid(format!("unknown tui.{key}")));
                    }
                }
                if let Some(value) = parsed.tui.get("start") {
                    tui.start = parse_tui_start(value)?;
                }
                if let Some(value) = parsed.tui.get("seasonal") {
                    tui.seasonal = parse_seasonal_mode(value)?;
                }
                if let Some(value) = parsed.tui.get("seasonal_motion") {
                    tui.seasonal_motion = match value.as_str() {
                        "true" => true,
                        "false" => false,
                        _ => return Err(Error::Invalid("tui.seasonal_motion must be true or false".into())),
                    };
                }
                for key in parsed.remote.keys() {
                    if !matches!(
                        key.as_str(),
                        "enabled"
                            | "wire_bind"
                            | "token"
                            | "host_name"
                            | "pair_wire"
                            | "pair_ota"
                            | "apk"
                            | "apk_version_code"
                            | "apk_version_name"
                    ) {
                        return Err(Error::Invalid(format!("unknown remote.{key}")));
                    }
                }
                if let Some(value) = parsed.remote.get("enabled") {
                    remote.enabled = match value.as_str() {
                        "true" => true,
                        "false" => false,
                        _ => {
                            return Err(Error::Invalid(
                                "remote.enabled must be true or false".into(),
                            ))
                        }
                    };
                }
                remote.wire_bind = parsed.remote.get("wire_bind").cloned();
                remote.token = parsed.remote.get("token").cloned();
                remote.host_name = parsed.remote.get("host_name").cloned();
                remote.pair_wire = parsed.remote.get("pair_wire").cloned();
                remote.pair_ota = parsed.remote.get("pair_ota").cloned();
                remote.apk = parsed.remote.get("apk").cloned().map(PathBuf::from);
                remote.apk_version_code = match parsed.remote.get("apk_version_code") {
                    None => None,
                    Some(value) => Some(value.parse::<i64>().map_err(|_| {
                        Error::Invalid("remote.apk_version_code is not a number".into())
                    })?),
                };
                remote.apk_version_name = parsed.remote.get("apk_version_name").cloned();
                teams_raw = parsed.teams;
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound && !explicit => {}
            Err(err) => return Err(err.into()),
        }
    }
    if remote.enabled {
        if let Some(token) = env_string("KEEL_REMOTE_TOKEN") {
            remote.token = Some(token);
        }
    }
    if let Some(value) = env_string("KEEL_SEASONAL") {
        tui.seasonal = parse_seasonal_mode(&value)?;
    }
    if let Some(value) = env_string("KEEL_TUI_START") {
        tui.start = parse_tui_start(&value)?;
    }
    if let Some(value) = spec.profile.as_deref() {
        profile = value.to_string();
    }
    if let Some(value) = spec.port.as_deref() {
        port = parse_port(value)?;
    }
    if let Some(path) = spec.publish_root {
        publish_root = path;
    }
    validate_profile(&profile)?;
    let config_dir = spec
        .xdg_config_home
        .clone()
        .unwrap_or_else(|| spec.home.join(".config"))
        .join("keel");
    let data_root = spec
        .xdg_data_home
        .unwrap_or_else(|| spec.home.join(".local/share"));
    let data_dir = data_root.join("keel").join(&profile);
    let work_root = match work_root_raw {
        Some(value) => expand_home(&value, &spec.home, "work_root")?,
        None => data_dir.clone(),
    };
    let teams = match teams_raw {
        Some((true, outbox, stuck_after)) => Some(TeamsNotify {
            enabled: true,
            outbox: expand_home(&outbox, &spec.home, "outbox")?,
            stuck_after,
        }),
        Some((false, _, _)) | None => None,
    };
    // No runtime dir: the socket sits next to the database, still mode 0600.
    let runtime_dir = match spec.xdg_runtime_dir {
        Some(dir) => dir.join("keel").join(&profile),
        None => data_dir.clone(),
    };
    if let Some(apk) = remote.apk.take() {
        remote.apk = Some(expand_home(&apk.to_string_lossy(), &spec.home, "remote.apk")?);
    }
    if let Some(dir) = artifacts.dir.take() {
        artifacts.dir = Some(expand_home(&dir.to_string_lossy(), &spec.home, "artifacts.dir")?);
    }
    if let Some(bind) = &artifacts.bind {
        validate_bind(bind, "artifacts.bind")?;
        let arts_port = bind.rsplit(':').next().and_then(|p| p.parse::<u16>().ok());
        if arts_port == Some(port) {
            return Err(Error::Invalid(
                "artifacts.bind must not use the document port".into(),
            ));
        }
    }
    if let Some(bind) = &remote.wire_bind {
        validate_wire_bind(bind)?;
        let wire_port = bind.rsplit(':').next().and_then(|p| p.parse::<u16>().ok());
        if remote.enabled && wire_port == Some(port) {
            return Err(Error::Invalid(
                "remote.wire_bind must not use the document port".into(),
            ));
        }
    }
    if let (Some(arts), Some(wire)) = (&artifacts.bind, &remote.wire_bind) {
        if remote.enabled && arts == wire {
            return Err(Error::Invalid(
                "artifacts.bind must not use remote.wire_bind".into(),
            ));
        }
    }
    for target in firmware.targets.values_mut() {
        target.app = expand_home(&target.app.to_string_lossy(), &spec.home, "firmware app")?;
        if let Some(sdk) = target.sdk_dir.take() {
            target.sdk_dir = Some(expand_home(&sdk.to_string_lossy(), &spec.home, "firmware sdk_dir")?);
        }
    }
    if let Some(default) = &firmware.default_target {
        if !firmware.targets.contains_key(default) {
            return Err(Error::Invalid(format!(
                "firmware.default_target {default:?} is not configured"
            )));
        }
    }
    if let Some(file) = client.token_file.take() {
        client.token_file = Some(expand_home(&file.to_string_lossy(), &spec.home, "client.token_file")?);
    }
    let chat_bridge = Some(default_chat_bridge(&runtime_dir));
    Ok(Config {
        profile,
        port,
        socket_path: runtime_dir.join("keel.sock"),
        lock_path: data_dir.join("keel.lock"),
        db_path: data_dir.join("keel.db"),
        docs_dir: data_dir.join("docs"),
        data_dir,
        work_root,
        runtime_dir,
        publish_root,
        config_dir,
        intakes,
        source_adapters,
        auto_plan,
        default_adapter,
        project,
        adapters,
        teams,
        pr_skill,
        pr_skills,
        chat_bridge,
        chat_adapter,
        chat_model,
        orchestrator_calendar,
        chat_skills,
        remote,
        one_click_envs,
        artifacts,
        firmware,
        client,
        tui,
    })
}

/// `"uat, sim"` to a set. Each name is a short lowercase word.
fn parse_envs(value: &str) -> Result<BTreeSet<String>> {
    let mut envs = BTreeSet::new();
    for name in value.split(',').map(str::trim).filter(|name| !name.is_empty()) {
        let name = name.to_ascii_lowercase();
        if name.len() > 16 || !name.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-') {
            return Err(Error::Invalid(format!("ops.one_click_envs {name:?} is not an env")));
        }
        envs.insert(name);
    }
    Ok(envs)
}

fn default_config_path(spec: &Spec) -> PathBuf {
    let base = spec
        .xdg_config_home
        .clone()
        .unwrap_or_else(|| spec.home.join(".config"));
    base.join("keel").join("config.toml")
}

fn validate_profile(profile: &str) -> Result<()> {
    let ok = !profile.is_empty()
        && profile.len() <= 64
        && profile
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if !ok {
        return Err(Error::Invalid(format!(
            "profile {profile:?} must be ASCII letters, digits, '_' or '-'"
        )));
    }
    Ok(())
}

/// `~/path` uses `home`. Anything else must already be absolute.
fn expand_home(value: &str, home: &Path, label: &str) -> Result<PathBuf> {
    let path = if value == "~" {
        home.to_path_buf()
    } else if let Some(rest) = value.strip_prefix("~/") {
        if rest.is_empty() {
            home.to_path_buf()
        } else {
            home.join(rest)
        }
    } else if value.starts_with('~') {
        return Err(Error::Invalid(format!(
            "{label} tilde must be ~/path, not another user"
        )));
    } else {
        PathBuf::from(value)
    };
    if !path.is_absolute() {
        return Err(Error::Invalid(format!(
            "{label} must be absolute, not {}",
            path.display()
        )));
    }
    Ok(path)
}

/// `worktrees/<item>/<slot>`. A directory already under the data folder is kept.
/// A missing one is created under `work_root`.
pub(crate) fn worktree_slot(
    data_dir: &Path,
    work_root: &Path,
    item_id: &str,
    slot: &str,
) -> PathBuf {
    let fresh = work_root.join("worktrees").join(item_id).join(slot);
    if data_dir == work_root {
        return fresh;
    }
    let legacy = data_dir.join("worktrees").join(item_id).join(slot);
    if legacy.is_dir() {
        legacy
    } else {
        fresh
    }
}

/// Roots of `worktrees/`, the data folder first. One entry when they are the same path.
pub(crate) fn worktree_roots(data_dir: &Path, work_root: &Path) -> Vec<PathBuf> {
    let legacy = data_dir.join("worktrees");
    let fresh = work_root.join("worktrees");
    if legacy == fresh {
        vec![legacy]
    } else {
        vec![legacy, fresh]
    }
}

pub(crate) fn scratch_dir(work_root: &Path) -> PathBuf {
    work_root.join("scratch")
}

fn validate_client_wire(value: &str) -> Result<()> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(());
    }
    let Some(rest) = value
        .strip_prefix("tls://")
        .or_else(|| value.strip_prefix("tcp://"))
    else {
        return Err(Error::Invalid("client.wire must start with tls:// or tcp://".into()));
    };
    let host = rest.rsplit_once(':').map(|(h, _)| h).unwrap_or("");
    let port = rest.rsplit_once(':').and_then(|(_, p)| p.parse::<u16>().ok());
    if host.is_empty() || port.is_none() {
        return Err(Error::Invalid("client.wire must be host:port".into()));
    }
    Ok(())
}

fn validate_wire_bind(value: &str) -> Result<()> {
    validate_bind(value, "remote.wire_bind")
}

fn validate_bind(value: &str, label: &str) -> Result<()> {
    let addr: std::net::SocketAddr = value
        .parse()
        .map_err(|_| Error::Invalid(format!("{label} {value:?} is not host:port")))?;
    if addr.port() == 0 {
        return Err(Error::Invalid(format!("{label} port must be fixed")));
    }
    Ok(())
}

fn parse_port(value: &str) -> Result<u16> {
    let port: u16 = value
        .trim()
        .parse()
        .map_err(|_| Error::Invalid(format!("port {value:?} is not a number")))?;
    if port == 0 {
        return Err(Error::Invalid("port 0 is not a fixed document port".into()));
    }
    Ok(port)
}

struct ParsedConfig {
    keys: BTreeMap<String, String>,
    intakes: Vec<IntakeSource>,
    source_adapters: BTreeMap<String, String>,
    auto_plan: BTreeSet<String>,
    /// `enabled`, the outbox string, then how long a file may sit. Absent when the table is absent.
    teams: Option<(bool, String, Duration)>,
    adapters: BTreeMap<String, String>,
    pr_skill: Option<String>,
    pr_skills: BTreeMap<String, String>,
    orchestrator: BTreeMap<String, String>,
    remote: BTreeMap<String, String>,
    ops: BTreeMap<String, String>,
    artifacts: BTreeMap<String, String>,
    firmware: BTreeMap<String, String>,
    firmware_targets: BTreeMap<String, BTreeMap<String, String>>,
    client: BTreeMap<String, String>,
    tui: BTreeMap<String, String>,
}

/// Root keys stay flat. `[intake.<name>]` is a source. Other tables are ignored.
fn parse_config(text: &str) -> Result<ParsedConfig> {
    let mut keys = BTreeMap::new();
    let mut intakes: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut teams: BTreeMap<String, String> = BTreeMap::new();
    let mut adapters: BTreeMap<String, String> = BTreeMap::new();
    let mut pr_skills: BTreeMap<String, String> = BTreeMap::new();
    let mut orchestrator: BTreeMap<String, String> = BTreeMap::new();
    let mut remote: BTreeMap<String, String> = BTreeMap::new();
    let mut ops: BTreeMap<String, String> = BTreeMap::new();
    let mut artifacts: BTreeMap<String, String> = BTreeMap::new();
    let mut firmware: BTreeMap<String, String> = BTreeMap::new();
    let mut firmware_targets: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut client: BTreeMap<String, String> = BTreeMap::new();
    let mut tui: BTreeMap<String, String> = BTreeMap::new();
    let mut section = Section::Root;
    for (idx, raw) in text.lines().enumerate() {
        let line = strip_comment(raw).trim().to_string();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            section = parse_section(&line)
                .map_err(|err| Error::Invalid(format!("line {}: {err}", idx + 1)))?;
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(Error::Invalid(format!(
                "line {}: expected key = value",
                idx + 1
            )));
        };
        let key = key.trim();
        if key.is_empty() || key.chars().any(|c| c.is_whitespace()) {
            return Err(Error::Invalid(format!("line {}: bad key", idx + 1)));
        }
        let value = parse_scalar(value.trim())
            .map_err(|err| Error::Invalid(format!("line {}: {err}", idx + 1)))?;
        match &section {
            Section::Root => {
                keys.insert(key.to_string(), value);
            }
            Section::Skip => {}
            Section::Intake(name) => {
                intakes
                    .entry(name.clone())
                    .or_default()
                    .insert(key.to_string(), value);
            }
            Section::NotifyTeams => {
                teams.insert(key.to_string(), value);
            }
            Section::Adapters => {
                adapters.insert(key.to_string(), value);
            }
            Section::PrSkills => {
                if !pr_skill_key_ok(key) {
                    return Err(Error::Invalid(format!(
                        "pr_skills key {key} must be org or org/repo"
                    )));
                }
                pr_skills.insert(key.to_string(), parse_pr_skill(&value)?);
            }
            Section::Orchestrator => {
                orchestrator.insert(key.to_string(), value);
            }
            Section::Remote => {
                remote.insert(key.to_string(), value);
            }
            Section::Ops => {
                ops.insert(key.to_string(), value);
            }
            Section::Artifacts => {
                artifacts.insert(key.to_string(), value);
            }
            Section::Firmware => {
                firmware.insert(key.to_string(), value);
            }
            Section::FirmwareTarget(name) => {
                firmware_targets
                    .entry(name.clone())
                    .or_default()
                    .insert(key.to_string(), value);
            }
            Section::Client => {
                client.insert(key.to_string(), value);
            }
            Section::Tui => {
                tui.insert(key.to_string(), value);
            }
        }
    }
    let mut parsed = Vec::new();
    let mut source_adapters = BTreeMap::new();
    let mut auto_plan = BTreeSet::new();
    for (name, table) in intakes {
        let enabled = table.get("enabled").map(String::as_str).unwrap_or("false");
        if enabled != "true" && enabled != "false" {
            return Err(Error::Invalid(format!(
                "intake.{name}.enabled must be true or false"
            )));
        }
        let adapter = match table.get("adapter") {
            None => None,
            Some(value) => Some(
                parse_worker_adapter(value)
                    .map_err(|err| Error::Invalid(format!("intake.{name}.adapter: {err}")))?,
            ),
        };
        if let Some(adapter) = adapter.clone() {
            source_adapters.insert(name.clone(), adapter);
        }
        let plans = match table.get("auto_plan") {
            None => false,
            Some(value) if value == "true" || value == "false" => value == "true",
            Some(_) => {
                return Err(Error::Invalid(format!(
                    "intake.{name}.auto_plan must be true or false"
                )));
            }
        };
        if plans {
            auto_plan.insert(name.clone());
        }
        if enabled != "true" {
            continue;
        }
        let every = table
            .get("every")
            .ok_or_else(|| Error::Invalid(format!("intake.{name}.every is required")))?;
        let skill = table
            .get("skill")
            .filter(|value| !value.is_empty())
            .ok_or_else(|| Error::Invalid(format!("intake.{name}.skill is required")))?;
        let timeout = match table.get("timeout") {
            None => INTAKE_TIMEOUT,
            Some(value) => parse_intake_timeout(value)?,
        };
        parsed.push(IntakeSource {
            name,
            every: parse_every(every)?,
            skill: skill.clone(),
            adapter,
            auto_plan: plans,
            timeout,
        });
    }
    let teams = if teams.is_empty() {
        None
    } else {
        let enabled = match teams.get("enabled").map(String::as_str) {
            None | Some("false") => false,
            Some("true") => true,
            Some(_) => {
                return Err(Error::Invalid(
                    "notify.teams.enabled must be true or false".into(),
                ))
            }
        };
        for key in teams.keys() {
            if key != "enabled" && key != "outbox" && key != "stuck_after" {
                return Err(Error::Invalid(format!("unknown notify.teams.{key}")));
            }
        }
        let outbox = if enabled {
            teams
                .get("outbox")
                .filter(|value| !value.is_empty())
                .cloned()
                .ok_or_else(|| Error::Invalid("notify.teams.outbox is required".into()))?
        } else {
            teams.get("outbox").cloned().unwrap_or_default()
        };
        let stuck_after = match teams.get("stuck_after") {
            None => Duration::from_secs(180),
            Some(value) => parse_span(value)?,
        };
        Some((enabled, outbox, stuck_after))
    };
    let adapters = parse_action_adapters(adapters)?;
    let pr_skill = match keys.get("pr_skill").map(String::as_str) {
        None | Some("") => None,
        Some(value) => Some(parse_pr_skill(value)?),
    };
    Ok(ParsedConfig {
        keys,
        intakes: parsed,
        source_adapters,
        auto_plan,
        teams,
        adapters,
        pr_skill,
        pr_skills,
        orchestrator,
        remote,
        ops,
        artifacts,
        firmware,
        firmware_targets,
        client,
        tui,
    })
}

fn parse_pr_skill(value: &str) -> Result<String> {
    let ok = (1..=80).contains(&value.len())
        && value.contains(':')
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | ':' | '.'));
    if !ok {
        return Err(Error::Invalid(format!(
            "pr skill {value:?} is not a name"
        )));
    }
    Ok(value.to_string())
}

fn pr_skill_key_ok(key: &str) -> bool {
    let mut parts = key.split('/');
    let Some(org) = parts.next() else {
        return false;
    };
    let repo = parts.next();
    if parts.next().is_some() {
        return false;
    }
    let part = |text: &str| {
        !text.is_empty()
            && text.len() <= 64
            && text
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
    };
    part(org) && repo.is_none_or(part)
}

const ACTION_ADAPTERS: &[&str] = &[
    "file",
    "plan",
    "revise",
    "implement",
    "review",
    "resolve",
    "resolve_review",
    "prepare",
    "apply",
];

fn parse_action_adapters(raw: BTreeMap<String, String>) -> Result<BTreeMap<String, String>> {
    let mut adapters = BTreeMap::new();
    for (action, value) in raw {
        if !ACTION_ADAPTERS.contains(&action.as_str()) {
            return Err(Error::Invalid(format!("unknown adapters.{action}")));
        }
        let worker = parse_worker_adapter(&value)
            .map_err(|err| Error::Invalid(format!("adapters.{action}: {err}")))?;
        adapters.insert(action, worker);
    }
    Ok(adapters)
}

fn parse_worker_adapter(value: &str) -> Result<String> {
    if matches!(value, "grok" | "claude") {
        Ok(value.to_string())
    } else {
        Err(Error::Invalid(format!(
            "adapter must be grok or claude, not {value}"
        )))
    }
}

fn parse_seasonal_mode(value: &str) -> Result<SeasonalMode> {
    match value.trim().to_ascii_lowercase().as_str() {
        "auto" => Ok(SeasonalMode::Auto),
        "on" => Ok(SeasonalMode::On),
        "off" => Ok(SeasonalMode::Off),
        _ => Err(Error::Invalid(format!(
            "tui.seasonal must be auto, on, or off, not {value:?}"
        ))),
    }
}

fn parse_tui_start(value: &str) -> Result<TuiStart> {
    match value.trim().to_ascii_lowercase().as_str() {
        "home" => Ok(TuiStart::Home),
        "board" => Ok(TuiStart::Board),
        _ => Err(Error::Invalid(format!(
            "tui.start must be home or board, not {value:?}"
        ))),
    }
}

enum Section {
    Root,
    Intake(String),
    NotifyTeams,
    Adapters,
    PrSkills,
    Orchestrator,
    Remote,
    Ops,
    Artifacts,
    Firmware,
    FirmwareTarget(String),
    Client,
    Tui,
    /// A table this binary does not read. Its keys are not root keys.
    Skip,
}

/// `[intake.<name>]` is a source. Any other table is skipped.
fn parse_section(line: &str) -> Result<Section> {
    if !line.ends_with(']') || !line.starts_with('[') {
        return Err(Error::Invalid("bad table".into()));
    }
    let name = line[1..line.len() - 1].trim();
    if name == "notify.teams" {
        return Ok(Section::NotifyTeams);
    }
    if name == "adapters" {
        return Ok(Section::Adapters);
    }
    if name == "pr_skills" {
        return Ok(Section::PrSkills);
    }
    if name == "orchestrator" {
        return Ok(Section::Orchestrator);
    }
    if name == "remote" {
        return Ok(Section::Remote);
    }
    if name == "ops" {
        return Ok(Section::Ops);
    }
    if name == "artifacts" {
        return Ok(Section::Artifacts);
    }
    if name == "firmware" {
        return Ok(Section::Firmware);
    }
    if name == "client" {
        return Ok(Section::Client);
    }
    if name == "tui" {
        return Ok(Section::Tui);
    }
    if let Some(rest) = name.strip_prefix("firmware.") {
        let ok = !rest.is_empty()
            && rest.len() <= 32
            && rest
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-');
        if !ok {
            return Err(Error::Invalid(format!("bad firmware target name {rest}")));
        }
        return Ok(Section::FirmwareTarget(rest.to_string()));
    }
    let Some(rest) = name.strip_prefix("intake.") else {
        return Ok(Section::Skip);
    };
    let ok = !rest.is_empty()
        && rest.len() <= 32
        && rest
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-');
    if !ok {
        return Err(Error::Invalid(format!("bad intake name {rest}")));
    }
    Ok(Section::Intake(rest.to_string()))
}

fn parse_every(value: &str) -> Result<Duration> {
    let seconds = span_seconds(value, "every")?;
    if seconds < 60 {
        return Err(Error::Invalid("intake every must be at least 60s".into()));
    }
    Ok(Duration::from_secs(seconds))
}

/// An intake run with no `timeout` key is closed after this long.
pub const INTAKE_TIMEOUT: Duration = Duration::from_secs(45 * 60);

fn parse_intake_timeout(value: &str) -> Result<Duration> {
    let seconds = span_seconds(value, "timeout")?;
    if seconds < 60 {
        return Err(Error::Invalid("intake timeout must be at least 60s".into()));
    }
    Ok(Duration::from_secs(seconds))
}

/// `stuck_after`. At least one second. The default, when the key is omitted, is 3 minutes.
fn parse_span(value: &str) -> Result<Duration> {
    let seconds = span_seconds(value, "stuck_after")?;
    if seconds < 1 {
        return Err(Error::Invalid("stuck_after must be at least 1s".into()));
    }
    Ok(Duration::from_secs(seconds))
}

fn span_seconds(value: &str, name: &str) -> Result<u64> {
    let value = value.trim();
    let (count, unit) = value
        .strip_suffix('s')
        .map(|count| (count, 1u64))
        .or_else(|| value.strip_suffix('m').map(|count| (count, 60)))
        .or_else(|| value.strip_suffix('h').map(|count| (count, 3600)))
        .ok_or_else(|| Error::Invalid(format!("{name} {value:?} must end in s, m, or h")))?;
    let count: u64 = count
        .parse()
        .map_err(|_| Error::Invalid(format!("{name} {value:?} is not a number")))?;
    Ok(count.saturating_mul(unit))
}

pub(crate) fn strip_comment(raw: &str) -> &str {
    let mut quote: Option<char> = None;
    for (idx, ch) in raw.char_indices() {
        match (quote, ch) {
            (None, '#') => return &raw[..idx],
            (None, '"' | '\'') => quote = Some(ch),
            (Some(q), c) if c == q => quote = None,
            _ => {}
        }
    }
    raw
}

pub(crate) fn parse_scalar(value: &str) -> Result<String> {
    if value.is_empty() {
        return Err(Error::Invalid("missing value".into()));
    }
    let bytes = value.as_bytes();
    if (bytes[0] == b'"' || bytes[0] == b'\'')
        && value.ends_with(bytes[0] as char)
        && value.len() >= 2
    {
        return Ok(value[1..value.len() - 1].to_string());
    }
    if value.chars().any(|c| c.is_whitespace()) {
        return Err(Error::Invalid(format!("unquoted value {value:?}")));
    }
    Ok(value.to_string())
}

fn env_string(key: &str) -> Option<String> {
    env::var(key).ok().filter(|value| !value.is_empty())
}

fn env_path(key: &str) -> Option<PathBuf> {
    env::var_os(key)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

#[cfg(test)]
pub(crate) fn isolated(root: &std::path::Path, port: u16) -> Config {
    let data_dir = root.join("data");
    let runtime_dir = root.join("run");
    Config {
        profile: "default".into(),
        port,
        data_dir: data_dir.clone(),
        work_root: data_dir.clone(),
        runtime_dir: runtime_dir.clone(),
        socket_path: runtime_dir.join("keel.sock"),
        lock_path: data_dir.join("keel.lock"),
        db_path: data_dir.join("keel.db"),
        docs_dir: data_dir.join("docs"),
        publish_root: root.join("artifacts"),
        config_dir: root.join("config"),
        intakes: Vec::new(),
        source_adapters: BTreeMap::new(),
        auto_plan: BTreeSet::new(),
        default_adapter: None,
        project: None,
        adapters: BTreeMap::new(),
        teams: None,
        pr_skill: None,
        pr_skills: BTreeMap::new(),
        chat_bridge: None,
        chat_adapter: "claude".into(),
        chat_model: None,
        orchestrator_calendar: false,
        chat_skills: Vec::new(),
        remote: RemoteConfig::default(),
        one_click_envs: BTreeSet::new(),
        artifacts: ArtifactsConfig {
            bind: None,
            ..ArtifactsConfig::default()
        },
        firmware: FirmwareConfig::default(),
        client: ClientConfig::default(),
        tui: TuiConfig::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(home: &str) -> Spec {
        Spec {
            home: PathBuf::from(home),
            xdg_data_home: None,
            xdg_runtime_dir: None,
            xdg_config_home: None,
            config_path: None,
            profile: None,
            port: None,
            publish_root: None,
        }
    }

    #[test]
    fn remote_config_parses_and_validates_bind_and_unknown_keys() {
        let dir = std::env::temp_dir().join(format!(
            "keel-cfg-remote-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(dir.join("cfg/keel")).unwrap();
        fs::write(
            dir.join("cfg/keel/config.toml"),
            "[remote]\nenabled = true\nwire_bind = \"127.0.0.1:7444\"\nhost_name = \"desk\"\npair_wire = \"tls://desk.ts.net:7432\"\npair_ota = \"https://desk.ts.net:8445\"\napk = \"~/keel.apk\"\n",
        )
        .unwrap();
        let mut good = spec("/home/op");
        good.xdg_config_home = Some(dir.join("cfg"));
        let cfg = resolve(good).unwrap();
        assert!(cfg.remote.enabled);
        assert_eq!(cfg.remote.wire_bind.as_deref(), Some("127.0.0.1:7444"));
        assert_eq!(cfg.remote.host_name.as_deref(), Some("desk"));
        assert_eq!(cfg.remote.apk, Some(PathBuf::from("/home/op/keel.apk")));

        fs::write(
            dir.join("cfg/keel/config.toml"),
            "[remote]\nenabled = true\nwire_bind = \"127.0.0.1:7431\"\n",
        )
        .unwrap();
        let mut collision = spec("/home/op");
        collision.xdg_config_home = Some(dir.join("cfg"));
        let err = resolve(collision).unwrap_err();
        assert!(err.to_string().contains("document port"), "{err}");

        fs::write(dir.join("cfg/keel/config.toml"), "[remote]\nbogus = 1\n").unwrap();
        let mut bad = spec("/home/op");
        bad.xdg_config_home = Some(dir.join("cfg"));
        assert!(resolve(bad).unwrap_err().to_string().contains("unknown remote.bogus"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn artifacts_config_parses_limits_and_validates_binds() {
        let dir = std::env::temp_dir().join(format!(
            "keel-cfg-artifacts-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(dir.join("cfg/keel")).unwrap();
        fs::write(
            dir.join("cfg/keel/config.toml"),
            "publish_root = \"\"\n[artifacts]\nenabled = true\nbind = \"127.0.0.1:7443\"\npublic_base = \"https://ai.example/\"\nmax_file_mb = 10\nmax_artifact_mb = 30\nmax_files = 50\n",
        )
        .unwrap();
        let mut good = spec("/home/op");
        good.xdg_config_home = Some(dir.join("cfg"));
        let cfg = resolve(good).unwrap();
        assert!(cfg.artifacts.enabled);
        assert_eq!(cfg.artifacts.bind.as_deref(), Some("127.0.0.1:7443"));
        assert_eq!(cfg.artifacts.public_base.as_deref(), Some("https://ai.example"));
        assert_eq!(cfg.artifacts.max_file_bytes, 10 * 1024 * 1024);
        assert_eq!(cfg.artifacts.max_artifact_bytes, 30 * 1024 * 1024);
        assert_eq!(cfg.artifacts.max_files, 50);
        assert!(cfg.publish_root.as_os_str().is_empty());

        fs::write(
            dir.join("cfg/keel/config.toml"),
            "[artifacts]\nbind = \"127.0.0.1:7431\"\n",
        )
        .unwrap();
        let mut collide = spec("/home/op");
        collide.xdg_config_home = Some(dir.join("cfg"));
        assert!(resolve(collide).unwrap_err().to_string().contains("document port"));

        fs::write(dir.join("cfg/keel/config.toml"), "[artifacts]\nbogus = 1\n").unwrap();
        let mut bad = spec("/home/op");
        bad.xdg_config_home = Some(dir.join("cfg"));
        assert!(resolve(bad).unwrap_err().to_string().contains("unknown artifacts.bogus"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn firmware_and_client_config_parse_and_validate() {
        let dir = std::env::temp_dir().join(format!(
            "keel-cfg-fw-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(dir.join("cfg/keel")).unwrap();
        fs::write(
            dir.join("cfg/keel/config.toml"),
            "[firmware]\ndefault_target = \"esp\"\n[firmware.esp]\nprofile = \"esp8266\"\napp = \"~/esp/app.bin\"\nsdk_dir = \"~/esp/sdk\"\ndefault_layout = \"full\"\n[client]\nwire = \"tls://ai:7432\"\ntoken_file = \"~/keel.token\"\nserial_port = \"/dev/ttyUSB0\"\nbaud = 921600\nmonitor_baud = 115200\nesptool = \"/bin/esptool\"\nreopen_monitor = false\n",
        )
        .unwrap();
        let mut good = spec("/home/op");
        good.xdg_config_home = Some(dir.join("cfg"));
        let cfg = resolve(good).unwrap();
        assert_eq!(cfg.firmware.default_target.as_deref(), Some("esp"));
        let target = cfg.firmware.targets.get("esp").unwrap();
        assert_eq!(target.profile, "esp8266");
        assert_eq!(target.app, PathBuf::from("/home/op/esp/app.bin"));
        assert_eq!(target.sdk_dir, Some(PathBuf::from("/home/op/esp/sdk")));
        assert_eq!(target.default_layout, "full");
        assert_eq!(cfg.client.wire.as_deref(), Some("tls://ai:7432"));
        assert_eq!(cfg.client.token_file, Some(PathBuf::from("/home/op/keel.token")));
        assert_eq!(cfg.client.baud, Some(921600));
        assert_eq!(cfg.client.monitor_baud, Some(115200));
        assert!(!cfg.client.reopen_monitor);

        fs::write(
            dir.join("cfg/keel/config.toml"),
            "[firmware.esp]\nprofile = \"bogus\"\napp = \"/x\"\n",
        )
        .unwrap();
        let mut bad = spec("/home/op");
        bad.xdg_config_home = Some(dir.join("cfg"));
        assert!(resolve(bad).unwrap_err().to_string().contains("unknown"));
        fs::write(
            dir.join("cfg/keel/config.toml"),
            "[client]\nhttp = \"https://x\"\n",
        )
        .unwrap();
        let mut bad = spec("/home/op");
        bad.xdg_config_home = Some(dir.join("cfg"));
        assert!(resolve(bad).unwrap_err().to_string().contains("unknown client.http"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tui_seasonal_config_parses_defaults_and_env_override() {
        struct EnvGuard(&'static str, Option<String>);
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                match &self.1 {
                    Some(value) => std::env::set_var(self.0, value),
                    None => std::env::remove_var(self.0),
                }
            }
        }
        let _seasonal_guard = EnvGuard("KEEL_SEASONAL", std::env::var("KEEL_SEASONAL").ok());
        let _start_guard = EnvGuard("KEEL_TUI_START", std::env::var("KEEL_TUI_START").ok());
        std::env::remove_var("KEEL_SEASONAL");
        std::env::remove_var("KEEL_TUI_START");
        let dir = std::env::temp_dir().join(format!(
            "keel-cfg-tui-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(dir.join("cfg/keel")).unwrap();
        let path = dir.join("cfg/keel/config.toml");
        let spec = || {
            let mut spec = spec("/home/op");
            spec.xdg_config_home = Some(dir.join("cfg"));
            spec
        };
        let cfg = resolve(spec()).unwrap();
        assert_eq!(cfg.tui.start, TuiStart::Home);
        assert_eq!(cfg.tui.seasonal, SeasonalMode::Auto);
        assert!(cfg.tui.seasonal_motion);

        fs::write(
            &path,
            "[tui]\nstart = \"board\"\nseasonal = \"off\"\nseasonal_motion = false\n",
        )
        .unwrap();
        let cfg = resolve(spec()).unwrap();
        assert_eq!(cfg.tui.start, TuiStart::Board);
        assert_eq!(cfg.tui.seasonal, SeasonalMode::Off);
        assert!(!cfg.tui.seasonal_motion);

        std::env::set_var("KEEL_SEASONAL", "on");
        std::env::set_var("KEEL_TUI_START", "home");
        let cfg = resolve(spec()).unwrap();
        assert_eq!(cfg.tui.seasonal, SeasonalMode::On);
        assert_eq!(cfg.tui.start, TuiStart::Home);
        std::env::remove_var("KEEL_SEASONAL");
        std::env::remove_var("KEEL_TUI_START");

        fs::write(&path, "[tui]\nstart = \"sideways\"\n").unwrap();
        assert!(resolve(spec()).unwrap_err().to_string().contains("tui.start"));

        fs::write(&path, "[tui]\nseasonal = \"maybe\"\n").unwrap();
        assert!(resolve(spec()).unwrap_err().to_string().contains("tui.seasonal"));
        fs::write(&path, "[tui]\nsparkle = true\n").unwrap();
        assert!(resolve(spec()).unwrap_err().to_string().contains("unknown tui.sparkle"));
        fs::write(&path, "[tui]\nseasonal_motion = \"yes\"\n").unwrap();
        assert!(resolve(spec()).unwrap_err().to_string().contains("tui.seasonal_motion"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_profile_paths_and_runtime_fallback() {
        let cfg = resolve(spec("/home/op")).unwrap();
        assert_eq!(cfg.profile, "default");
        assert_eq!(cfg.port, 7431);
        assert_eq!(
            cfg.data_dir,
            PathBuf::from("/home/op/.local/share/keel/default")
        );
        assert_eq!(
            cfg.db_path,
            PathBuf::from("/home/op/.local/share/keel/default/keel.db")
        );
        assert_eq!(
            cfg.socket_path,
            PathBuf::from("/home/op/.local/share/keel/default/keel.sock")
        );
        assert_eq!(cfg.lock_path, cfg.data_dir.join("keel.lock"));
        assert_eq!(
            cfg.publish_root,
            PathBuf::from("/home/op/agent-artifacts/local/artifacts")
        );
    }

    #[test]
    fn xdg_dirs_split_socket_from_data() {
        let mut spec = spec("/home/op");
        spec.xdg_data_home = Some(PathBuf::from("/data"));
        spec.xdg_runtime_dir = Some(PathBuf::from("/run/user/1"));
        spec.xdg_config_home = Some(PathBuf::from("/cfg"));
        spec.profile = Some("work".into());
        spec.port = Some("8000".into());
        spec.publish_root = Some(PathBuf::from("/tmp/pub"));
        let cfg = resolve(spec).unwrap();
        assert_eq!(cfg.data_dir, PathBuf::from("/data/keel/work"));
        assert_eq!(
            cfg.socket_path,
            PathBuf::from("/run/user/1/keel/work/keel.sock")
        );
        assert_eq!(cfg.lock_path, PathBuf::from("/data/keel/work/keel.lock"));
        assert_eq!(cfg.port, 8000);
        assert_eq!(cfg.publish_root, PathBuf::from("/tmp/pub"));
        assert_eq!(cfg.config_dir, PathBuf::from("/cfg/keel"));
        assert_eq!(cfg.card_url("k_abc"), "http://127.0.0.1:8000/i/k_abc/card");
    }

    #[test]
    fn config_file_then_env_override() {
        let dir = std::env::temp_dir().join(format!(
            "keel-cfg-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(dir.join("cfg/keel")).unwrap();
        fs::write(
            dir.join("cfg/keel/config.toml"),
            "profile = \"lab\"\nport = 7440\npublish_root = \"/cfg/pub\"\n# comment\n",
        )
        .unwrap();
        let mut from_file = spec("/home/op");
        from_file.xdg_config_home = Some(dir.join("cfg"));
        let cfg = resolve(from_file).unwrap();
        assert_eq!(cfg.profile, "lab");
        assert_eq!(cfg.port, 7440);
        assert_eq!(cfg.publish_root, PathBuf::from("/cfg/pub"));

        let mut from_env = spec("/home/op");
        from_env.xdg_config_home = Some(dir.join("cfg"));
        from_env.profile = Some("other".into());
        from_env.port = Some("7441".into());
        from_env.publish_root = Some(PathBuf::from("/env/pub"));
        let cfg = resolve(from_env).unwrap();
        assert_eq!(cfg.profile, "other");
        assert_eq!(cfg.port, 7441);
        assert_eq!(cfg.publish_root, PathBuf::from("/env/pub"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pr_skill_matches_repo_then_org_then_default() {
        let dir = std::env::temp_dir().join(format!(
            "keel-cfg-pr-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(dir.join("cfg/keel")).unwrap();
        fs::write(
            dir.join("cfg/keel/config.toml"),
            "pr_skill = \"name:pr\"\n[pr_skills]\nacme = \"acme:pr\"\nacme/widget = \"widget:pr\"\n",
        )
        .unwrap();
        let mut from_file = spec("/home/op");
        from_file.xdg_config_home = Some(dir.join("cfg"));
        let cfg = resolve(from_file).unwrap();
        assert_eq!(cfg.pr_skill_for(None), Some("name:pr"));
        assert_eq!(cfg.pr_skill_for(Some("acme/other")), Some("acme:pr"));
        assert_eq!(cfg.pr_skill_for(Some("acme/widget")), Some("widget:pr"));
        assert_eq!(cfg.pr_skill_for(Some("other/widget")), Some("name:pr"));

        fs::write(dir.join("cfg/keel/config.toml"), "pr_skill = \"noscope\"\n").unwrap();
        let mut bad = spec("/home/op");
        bad.xdg_config_home = Some(dir.join("cfg"));
        let err = resolve(bad).unwrap_err();
        assert!(err.to_string().contains("pr skill"), "{err}");

        fs::write(
            dir.join("cfg/keel/config.toml"),
            "[pr_skills]\nacme/widget/extra = \"name:pr\"\n",
        )
        .unwrap();
        let mut bad_key = spec("/home/op");
        bad_key.xdg_config_home = Some(dir.join("cfg"));
        let err = resolve(bad_key).unwrap_err();
        assert!(err.to_string().contains("org or org/repo"), "{err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn project_is_normalized_and_a_bad_tag_is_rejected() {
        let dir = std::env::temp_dir().join(format!(
            "keel-cfg-project-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(dir.join("cfg/keel")).unwrap();
        fs::write(dir.join("cfg/keel/config.toml"), "project = \"#Plant\"\n").unwrap();
        let mut good = spec("/home/op");
        good.xdg_config_home = Some(dir.join("cfg"));
        let cfg = resolve(good).unwrap();
        assert_eq!(cfg.project.as_deref(), Some("plant"));

        fs::write(dir.join("cfg/keel/config.toml"), "project = \"##plant\"\n").unwrap();
        let mut bad = spec("/home/op");
        bad.xdg_config_home = Some(dir.join("cfg"));
        let err = resolve(bad).unwrap_err();
        assert!(err.to_string().contains("project"), "{err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ops_one_click_envs_parse_and_reject_unknown_keys() {
        let parsed = parse_config("[ops]\none_click_envs = \"UAT, sim\"\n").unwrap();
        assert_eq!(parsed.ops.get("one_click_envs").map(String::as_str), Some("UAT, sim"));
        let envs = parse_envs("UAT, sim").unwrap();
        assert!(envs.contains("uat") && envs.contains("sim") && envs.len() == 2);
        assert!(parse_envs("").unwrap().is_empty());
        assert!(parse_envs("prod;drop").is_err());
    }

    #[test]
    fn orchestrator_skills_accept_the_keel_prefix_and_dedupe() {
        let dir = std::env::temp_dir().join(format!(
            "keel-cfg-orch-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(dir.join("cfg/keel")).unwrap();
        fs::write(
            dir.join("cfg/keel/config.toml"),
            "[orchestrator]\nskills = \"keel:teams-intake, teams-intake\"\nadapter = \"grok\"\nmodel = \"deepseek-v4.1-flash\"\ncalendar_read = true\n",
        )
        .unwrap();
        let mut good = spec("/home/op");
        good.xdg_config_home = Some(dir.join("cfg"));
        let cfg = resolve(good).unwrap();
        assert_eq!(cfg.chat_skills, vec!["teams-intake"]);
        assert_eq!(cfg.chat_adapter, "grok");
        assert_eq!(cfg.chat_model.as_deref(), Some("deepseek-v4.1-flash"));
        assert!(cfg.orchestrator_calendar);

        fs::write(
            dir.join("cfg/keel/config.toml"),
            "[orchestrator]\nskills = \"bad name\"\n",
        )
        .unwrap();
        let mut bad = spec("/home/op");
        bad.xdg_config_home = Some(dir.join("cfg"));
        let err = resolve(bad).unwrap_err();
        assert!(err.to_string().contains("orchestrator skills"), "{err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_bad_profile_and_port() {
        let mut bad_profile = spec("/home/op");
        bad_profile.profile = Some("../x".into());
        assert!(resolve(bad_profile).is_err());
        let mut bad_port = spec("/home/op");
        bad_port.port = Some("0".into());
        assert!(resolve(bad_port).is_err());
    }

    #[test]
    fn intake_block_is_scheduled_only_when_enabled() {
        let parsed = parse_config(
            "\
profile = \"default\"
[other]
port = \"9\"
[intake.teams]
enabled = true
every = \"15m\"
skill = \"keel:teams-intake\"
[intake.off]
enabled = false
every = \"15m\"
skill = \"keel:teams-intake\"
",
        )
        .unwrap();
        assert_eq!(
            parsed.keys.get("profile").map(String::as_str),
            Some("default")
        );
        assert!(parsed.keys.get("port").is_none());
        assert_eq!(parsed.intakes.len(), 1);
        assert_eq!(parsed.intakes[0].name, "teams");
        assert_eq!(parsed.intakes[0].every, Duration::from_secs(15 * 60));
        assert_eq!(parsed.intakes[0].skill, "keel:teams-intake");
        assert!(!parsed.intakes[0].auto_plan);
        assert_eq!(parsed.intakes[0].timeout, INTAKE_TIMEOUT);
        assert!(parsed.auto_plan.is_empty());
        let timed = parse_config(
            "[intake.teams]\nenabled = true\nevery = \"15m\"\nskill = \"x\"\ntimeout = \"20m\"\n",
        )
        .unwrap();
        assert_eq!(timed.intakes[0].timeout, Duration::from_secs(20 * 60));
        assert!(parse_config(
            "[intake.teams]\nenabled = true\nevery = \"15m\"\nskill = \"x\"\ntimeout = \"10s\"\n"
        )
        .is_err());
        assert!(
            parse_config("[intake.teams]\nenabled = true\nevery = \"30s\"\nskill = \"x\"\n")
                .is_err()
        );
        assert!(parse_config("[intake.teams]\nenabled = true\nevery = \"15m\"\n").is_err());
        assert!(parse_config(
            "[intake.teams]\nenabled = \"yes\"\nevery = \"15m\"\nskill = \"x\"\n"
        )
        .is_err());
        assert!(parse_config("[intake.]\nenabled = true\n").is_err());
    }

    #[test]
    fn adapter_flag_beats_the_source_block_which_beats_the_default() {
        let dir = std::env::temp_dir().join(format!(
            "keel-adapter-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(dir.join("cfg/keel")).unwrap();
        fs::write(
            dir.join("cfg/keel/config.toml"),
            "\
default_adapter = \"grok\"
[intake.teams]
enabled = true
every = \"15m\"
skill = \"keel:teams-intake\"
adapter = \"claude\"
auto_plan = true
[intake.paused]
enabled = false
adapter = \"claude\"
auto_plan = true
[intake.plain]
enabled = false
",
        )
        .unwrap();
        let mut from_file = spec("/home/op");
        from_file.xdg_config_home = Some(dir.join("cfg"));
        let cfg = resolve(from_file).unwrap();
        assert_eq!(cfg.default_adapter.as_deref(), Some("grok"));
        assert_eq!(cfg.intakes.len(), 1);
        assert_eq!(cfg.intakes[0].name, "teams");
        assert_eq!(cfg.intakes[0].adapter.as_deref(), Some("claude"));
        assert!(cfg.intakes[0].auto_plan);
        assert!(cfg.auto_plan.contains("teams"));
        assert!(cfg.auto_plan.contains("paused"));
        assert!(!cfg.auto_plan.contains("plain"));
        assert!(!cfg.intakes.iter().any(|source| source.name == "paused"));
        assert_eq!(
            cfg.item_adapter("teams", Some("grok")).unwrap().as_deref(),
            Some("grok")
        );
        assert_eq!(
            cfg.item_adapter("teams", None).unwrap().as_deref(),
            Some("claude")
        );
        assert_eq!(
            cfg.item_adapter("paused", None).unwrap().as_deref(),
            Some("claude")
        );
        assert_eq!(
            cfg.item_adapter("plain", None).unwrap().as_deref(),
            Some("grok")
        );
        assert_eq!(
            cfg.item_adapter("other", None).unwrap().as_deref(),
            Some("grok")
        );
        assert_eq!(cfg.action_adapter("grok", "file"), "grok");
        assert_eq!(cfg.action_adapter("claude", "implement"), "claude");
        assert!(cfg.item_adapter("teams", Some("codex")).is_err());
        assert!(parse_config("[intake.paused]\nenabled = false\nadapter = \"codex\"\n").is_err());
        assert!(parse_config("[intake.paused]\nenabled = false\nauto_plan = \"yes\"\n").is_err());

        fs::write(
            dir.join("cfg/keel/config.toml"),
            "default_adapter = \"codex\"\n",
        )
        .unwrap();
        let mut bad = spec("/home/op");
        bad.xdg_config_home = Some(dir.join("cfg"));
        assert!(resolve(bad).is_err());

        fs::write(
            dir.join("cfg/keel/config.toml"),
            "\
[adapters]
file = \"grok\"
implement = \"claude\"
",
        )
        .unwrap();
        let mut split = spec("/home/op");
        split.xdg_config_home = Some(dir.join("cfg"));
        let cfg = resolve(split).unwrap();
        assert_eq!(cfg.action_adapter("claude", "file"), "grok");
        assert_eq!(cfg.action_adapter("grok", "implement"), "claude");
        assert_eq!(cfg.action_adapter("grok", "plan"), "grok");
        assert!(parse_config("[adapters]\nfile = \"codex\"\n").is_err());
        assert!(parse_config("[adapters]\nship = \"grok\"\n").is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn work_root_defaults_to_data_and_keeps_an_existing_slot() {
        let cfg = resolve(spec("/home/op")).unwrap();
        assert_eq!(cfg.work_root, cfg.data_dir);

        let dir = std::env::temp_dir().join(format!(
            "keel-work-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(dir.join("cfg/keel")).unwrap();
        fs::write(
            dir.join("cfg/keel/config.toml"),
            "work_root = \"~/git-local/.keel\"\n",
        )
        .unwrap();
        let mut from_file = spec("/home/op");
        from_file.xdg_config_home = Some(dir.join("cfg"));
        let cfg = resolve(from_file).unwrap();
        assert_eq!(cfg.work_root, PathBuf::from("/home/op/git-local/.keel"));
        assert_ne!(cfg.work_root, cfg.data_dir);

        fs::write(
            dir.join("cfg/keel/config.toml"),
            "work_root = \"relative\"\n",
        )
        .unwrap();
        let mut relative = spec("/home/op");
        relative.xdg_config_home = Some(dir.join("cfg"));
        assert!(resolve(relative).is_err());
        fs::write(
            dir.join("cfg/keel/config.toml"),
            "work_root = \"~other/x\"\n",
        )
        .unwrap();
        let mut other = spec("/home/op");
        other.xdg_config_home = Some(dir.join("cfg"));
        assert!(resolve(other).is_err());

        let data = dir.join("data");
        let work = dir.join("work");
        let legacy = data.join("worktrees").join("k_old").join("plan");
        fs::create_dir_all(&legacy).unwrap();
        assert_eq!(worktree_slot(&data, &work, "k_old", "plan"), legacy);
        assert_eq!(
            worktree_slot(&data, &work, "k_old", "j_new"),
            work.join("worktrees").join("k_old").join("j_new")
        );
        assert_eq!(
            worktree_slot(&data, &data, "k_new", "plan"),
            data.join("worktrees").join("k_new").join("plan")
        );
        assert_eq!(worktree_roots(&data, &data), vec![data.join("worktrees")]);
        assert_eq!(
            worktree_roots(&data, &work),
            vec![data.join("worktrees"), work.join("worktrees")]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn teams_notify_is_off_until_enabled_and_the_outbox_expands() {
        assert!(parse_config("[notify.teams]\nenabled = true\n").is_err());
        assert!(
            parse_config("[notify.teams]\nenabled = true\noutbox = \"/tmp/out\"\nextra = 1\n")
                .is_err()
        );
        let off = parse_config("[notify.teams]\nenabled = false\n").unwrap();
        assert_eq!(
            off.teams,
            Some((false, String::new(), Duration::from_secs(180)))
        );
        let waited =
            parse_config("[notify.teams]\nenabled = false\nstuck_after = \"5m\"\n").unwrap();
        assert_eq!(waited.teams.unwrap().2, Duration::from_secs(300));
        assert!(parse_config("[notify.teams]\nenabled = false\nstuck_after = \"0s\"\n").is_err());

        let dir = std::env::temp_dir().join(format!(
            "keel-teams-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(dir.join("cfg/keel")).unwrap();
        fs::write(
            dir.join("cfg/keel/config.toml"),
            "[notify.teams]\nenabled = true\noutbox = \"~/TeamsOutbox\"\n",
        )
        .unwrap();
        let mut from_file = spec("/home/op");
        from_file.xdg_config_home = Some(dir.join("cfg"));
        let cfg = resolve(from_file).unwrap();
        let teams = cfg.teams.expect("enabled");
        assert!(teams.enabled);
        assert_eq!(teams.outbox, PathBuf::from("/home/op/TeamsOutbox"));
        assert_eq!(teams.stuck_after, Duration::from_secs(180));
        let _ = fs::remove_dir_all(&dir);
    }
}
