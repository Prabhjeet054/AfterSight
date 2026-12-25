//! On-disk settings. Field names are the TOML keys.

use serde::{Deserialize, Serialize};

use crate::error::ConfigError;
use crate::migrate::{Migrator, CURRENT_SCHEMA_VERSION};
use crate::phase1::{
    AudioDevices, AudioSettings, ConsentSettings, GovernorSettings, LlmSettings, SearchSettings,
};
use crate::phase2::{
    CloudSettings, EgressSettings, LensSettings, MemorySettings, PlatformSettings, VisionSettings,
};

/// Bundle ids excluded before a frame is captured.
///
/// Password managers and the system privacy surfaces are named explicitly,
/// as macOS bundle ids, Windows image names and Linux app ids (desktop file
/// ids, executable names, `WM_CLASS`; matched without case).
/// `placeholder.banking.app` matches nothing; replace it in the file with the
/// banks you use. Removing a default id is a file edit, which the daemon audits.
pub const DEFAULT_EXCLUDED_BUNDLE_IDS: &[&str] = &[
    "com.1password.1password",
    "com.agilebits.onepassword7",
    "com.bitwarden.desktop",
    "com.lastpass.LastPass",
    "com.dashlane.Dashlane",
    "org.keepassxc.keepassxc",
    "com.apple.Passwords",
    "com.apple.keychainaccess",
    "com.apple.systempreferences",
    // Windows: the lowercase image file name of the process
    // (`docs/adr/0044-windows-capture-api.md`). Keep in step with
    // `WINDOWS_DEFAULT_EXCLUDED_IMAGES`.
    "1password.exe",
    "bitwarden.exe",
    "keepassxc.exe",
    "keepass.exe",
    "credentialuibroker.exe",
    "systemsettings.exe",
    // Linux (`docs/adr/0045-linux-capture-wayland-x11.md`): password
    // managers, keyring and pinentry prompts, settings. Keep in step with
    // `LINUX_DEFAULT_EXCLUDED_APPS`. (`com.bitwarden.desktop` and
    // `org.keepassxc.keepassxc` above are also their Linux desktop ids.)
    "1password",
    "bitwarden",
    "keepassxc",
    "seahorse",
    "org.gnome.seahorse.application",
    "org.gnome.world.secrets",
    "kwalletmanager5",
    "org.kde.kwalletmanager5",
    "org.kde.kwalletmanager",
    "ksecretd",
    "org.kde.ksecretd",
    "kwalletd6",
    "gcr-prompter",
    "pinentry-qt",
    "pinentry-gnome3",
    "pinentry-gtk",
    "polkit-kde-authentication-agent-1",
    "gnome-control-center",
    "org.gnome.settings",
    "systemsettings",
    "org.kde.systemsettings",
    "placeholder.banking.app",
];

/// The Linux entries of [`DEFAULT_EXCLUDED_BUNDLE_IDS`]. The version 3 to 4
/// migration adds them to an upgraded file's list.
pub const LINUX_DEFAULT_EXCLUDED_APPS: &[&str] = &[
    "1password",
    "bitwarden",
    "keepassxc",
    "seahorse",
    "org.gnome.seahorse.application",
    "org.gnome.world.secrets",
    "kwalletmanager5",
    "org.kde.kwalletmanager5",
    "org.kde.kwalletmanager",
    "ksecretd",
    "org.kde.ksecretd",
    "kwalletd6",
    "gcr-prompter",
    "pinentry-qt",
    "pinentry-gnome3",
    "pinentry-gtk",
    "polkit-kde-authentication-agent-1",
    "gnome-control-center",
    "org.gnome.settings",
    "systemsettings",
    "org.kde.systemsettings",
];

/// The Windows entries of [`DEFAULT_EXCLUDED_BUNDLE_IDS`]. The version 2 to
/// 3 migration adds them to an upgraded file's list, so an upgrade is not
/// reported as the file dropping defaults.
pub const WINDOWS_DEFAULT_EXCLUDED_IMAGES: &[&str] = &[
    "1password.exe",
    "bitwarden.exe",
    "keepassxc.exe",
    "keepass.exe",
    "credentialuibroker.exe",
    "systemsettings.exe",
];

/// Bundle ids whose text comes from OCR even when the accessibility tree has text.
///
/// These are remote-desktop and canvas apps, where the tree is empty or names
/// the window rather than the picture. Game bundle ids are not a stable set;
/// add the ones you run in `settings.toml`. An empty list in the file turns
/// this preference off. A missing key keeps this list.
pub const DEFAULT_OCR_PREFERRED_BUNDLE_IDS: &[&str] = &[
    "com.microsoft.rdc.macos",
    "com.apple.ScreenSharing",
    "com.teamviewer.TeamViewer",
    "com.realvnc.vncviewer",
    "com.figma.Desktop",
    "com.bohemiancoding.sketch3",
    "com.adobe.Photoshop",
    "com.seriflabs.affinityphoto2",
];

fn default_ocr_preferred_bundle_ids() -> Vec<String> {
    DEFAULT_OCR_PREFERRED_BUNDLE_IDS.iter().map(|id| (*id).to_owned()).collect()
}

/// Bundle ids that `aftersight mcp` leaves out of every result.
///
/// Messaging apps hold other people's words, which is the content an AI client
/// is most likely to be steered by. They are still captured and searchable in
/// the app and the CLI. An empty list in the file turns this off. A missing key
/// keeps this list.
pub const DEFAULT_MCP_EXCLUDED_BUNDLE_IDS: &[&str] = &[
    "com.apple.MobileSMS",
    "net.whatsapp.WhatsApp",
    "org.whispersystems.signal-desktop",
    "ru.keepcoder.Telegram",
    "com.tdesktop.Telegram",
    "com.hnc.Discord",
    "com.facebook.archon",
];

/// Most entries `mcp.excluded_bundle_ids` may hold.
pub const MAX_MCP_EXCLUDED_BUNDLE_IDS: usize = 512;

fn default_mcp_excluded_bundle_ids() -> Vec<String> {
    DEFAULT_MCP_EXCLUDED_BUNDLE_IDS.iter().map(|id| (*id).to_owned()).collect()
}

const TOML_HEADER: &str = "\
# Aftersight settings.
# There is no setting that disables API authentication. Every route except
# GET /v1/ping requires a bearer token.
";

/// The settings file at `<config_dir>/settings.toml`.
///
/// Unknown keys are errors. A typo such as `scrub_levle` must not be ignored,
/// because the typed field would keep a quieter default and look intentional.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields, default)]
pub struct Settings {
    /// File shape this build writes. Older files are migrated to 3 on load.
    #[cfg_attr(feature = "openapi", schema(minimum = 1))]
    pub schema_version: u32,
    /// When and how frames are taken.
    pub capture: CaptureSettings,
    /// What is never captured, and how text is scrubbed.
    pub privacy: PrivacySettings,
    /// How long frames are kept.
    pub retention: RetentionSettings,
    /// Local API transports. Authentication is not configurable.
    pub api: ApiSettings,
    /// Menu bar and login behavior.
    pub ui: UiSettings,
    /// What `aftersight mcp` may return to an AI client.
    pub mcp: McpSettings,
    /// Audio capture. Off by default.
    pub audio: AudioSettings,
    /// The jurisdiction and notice the user acknowledged for audio.
    pub consent: ConsentSettings,
    /// Local semantic search.
    pub search: SearchSettings,
    /// Local chat through Ollama on loopback. Off by default.
    pub llm: LlmSettings,
    /// Background ML budgets.
    pub governor: GovernorSettings,
    /// Network policy (Phase 2). Offline mode is on by default.
    pub egress: EgressSettings,
    /// Opt-in cloud providers (Phase 2). None by default.
    pub cloud: CloudSettings,
    /// The lens runtime (Phase 2).
    pub lenses: LensSettings,
    /// Entities, episodes and suggestions (Phase 2).
    pub memory: MemorySettings,
    /// Visual search (Phase 2).
    pub vision: VisionSettings,
    /// Per-OS choices (Phase 2).
    pub platform: PlatformSettings,
}

/// Capture timing, monitors, and JPEG bounds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields, default)]
pub struct CaptureSettings {
    /// When false, the daemon captures nothing.
    pub enabled: bool,
    /// Seconds between captures while the user is idle.
    #[cfg_attr(feature = "openapi", schema(minimum = 5, maximum = 600))]
    pub idle_capture_interval_secs: u32,
    /// Minimum milliseconds between captures while the user is active.
    #[cfg_attr(feature = "openapi", schema(minimum = 1, maximum = 60_000))]
    pub min_interval_ms: u32,
    /// `"all"` or a list of monitor ids.
    pub monitors: Monitors,
    /// JPEG quality, 30 through 95.
    #[cfg_attr(feature = "openapi", schema(minimum = 30, maximum = 95))]
    pub jpeg_quality: u32,
    /// Longest edge of a stored frame, in pixels.
    #[cfg_attr(feature = "openapi", schema(minimum = 1, maximum = 16_384))]
    pub max_frame_dimension: u32,
}

/// Which displays to capture.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Monitors {
    /// Every attached display.
    #[default]
    All,
    /// Only these display identifiers.
    List(Vec<String>),
}

/// Privacy gates. Environment and CLI overrides can add to these, not remove them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields, default)]
pub struct PrivacySettings {
    /// macOS bundle ids that are never captured.
    #[cfg_attr(feature = "openapi", schema(min_length = 1))]
    pub excluded_bundle_ids: Vec<String>,
    /// Glob patterns matched against window titles. A match skips the frame.
    #[cfg_attr(feature = "openapi", schema(min_length = 1))]
    pub excluded_window_title_patterns: Vec<String>,
    /// Skip private and incognito browser windows.
    pub skip_private_browsing: bool,
    /// How aggressively captured text is scrubbed before it is stored.
    pub scrub_level: ScrubLevel,
    /// Stop capture while the screen is locked.
    pub pause_on_screen_lock: bool,
    /// Bundle ids that are recognized with OCR even when the accessibility tree has text.
    #[serde(default = "default_ocr_preferred_bundle_ids")]
    #[cfg_attr(feature = "openapi", schema(min_length = 1))]
    pub ocr_preferred_bundle_ids: Vec<String>,
    /// Re-process images stored before image-region redaction (ADR 0028) in
    /// the background: decrypt, OCR, paint over redacted text, re-encrypt,
    /// and replace each file. Off by default; runs under the governor.
    pub redact_existing_images: bool,
}

/// Scrubber strictness. `strict` is the default and the stronger choice.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "lowercase")]
pub enum ScrubLevel {
    /// Drop every pattern the scrubber knows, including ambiguous ones.
    #[default]
    Strict,
    /// Drop high-confidence secrets only.
    Standard,
}

/// How long captured data may occupy disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields, default)]
pub struct RetentionSettings {
    /// Days to keep a frame.
    #[cfg_attr(feature = "openapi", schema(minimum = 1, maximum = 3_650))]
    pub keep_days: u32,
    /// Stop capture when the data directory exceeds this many gigabytes.
    #[cfg_attr(feature = "openapi", schema(minimum = 1, maximum = 100_000))]
    pub max_storage_gb: u32,
    /// When the store is still over `max_storage_gb` after audio, screen media,
    /// and vectors, also delete the oldest transcripts and frame text.
    pub shred_text_over_cap: bool,
}

/// How the local API listens.
///
/// There is deliberately no `auth_enabled`, `disable_auth`, or similar field.
/// Captured frames contain passwords, bank pages, and messages. A boolean that
/// turned authentication off would be one typo, or one `AFTERSIGHT_*` variable,
/// away from serving that data to any local process. The token check stays in
/// the API crate and cannot be configured away.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields, default)]
pub struct ApiSettings {
    /// Listen on the Unix socket under the data directory.
    pub uds_enabled: bool,
    /// Listen on `127.0.0.1` only. Off unless the operator turns it on in the file.
    pub tcp_enabled: bool,
    /// TCP port used when `tcp_enabled` is true. Still stored when TCP is off.
    #[cfg_attr(feature = "openapi", schema(minimum = 1_024, maximum = 65_535))]
    pub tcp_port: u32,
}

/// Desktop integration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields, default)]
pub struct UiSettings {
    /// Start Aftersight at login.
    pub launch_at_login: bool,
    /// Show the menu bar icon. Must stay on while capture or audio is enabled.
    pub show_menu_bar_indicator: bool,
    /// Global shortcut that toggles pause, such as `Alt+Super+P` (⌥⌘P). Empty
    /// turns the shortcut off. See [`valid_shortcut`] for the grammar.
    #[cfg_attr(
        feature = "openapi",
        schema(
            max_length = 32,
            pattern = "^$|^(Ctrl\\+)?(Alt\\+)?(Shift\\+)?(Super\\+)?([A-Z0-9]|F[1-9]|F1[0-2])$"
        )
    )]
    pub pause_shortcut: String,
    /// Global shortcut that toggles the audio mute, such as `Alt+Super+M`
    /// (⌥⌘M). Empty turns the shortcut off. Same grammar as `pause_shortcut`.
    #[cfg_attr(
        feature = "openapi",
        schema(
            max_length = 32,
            pattern = "^$|^(Ctrl\\+)?(Alt\\+)?(Shift\\+)?(Super\\+)?([A-Z0-9]|F[1-9]|F1[0-2])$"
        )
    )]
    pub mute_audio_shortcut: String,
}

/// The default pause shortcut: ⌥⌘P.
pub const DEFAULT_PAUSE_SHORTCUT: &str = "Alt+Super+P";

/// The default audio mute shortcut: ⌥⌘M.
pub const DEFAULT_MUTE_AUDIO_SHORTCUT: &str = "Alt+Super+M";

/// Modifiers a shortcut may use, in the only order it may name them.
const SHORTCUT_MODIFIERS: [&str; 4] = ["Ctrl", "Alt", "Shift", "Super"];

/// True for `""` (off) or a canonical shortcut: modifiers from `Ctrl`, `Alt`,
/// `Shift`, `Super`, each at most once and in that order, then one key `A`–`Z`,
/// `0`–`9`, or `F1`–`F12`. At least one of `Ctrl`, `Alt`, or `Super` is required,
/// so a bare letter or `Shift+letter` cannot swallow ordinary typing.
#[must_use]
pub fn valid_shortcut(shortcut: &str) -> bool {
    if shortcut.is_empty() {
        return true;
    }
    if shortcut.len() > 32 {
        return false;
    }
    let mut parts: Vec<&str> = shortcut.split('+').collect();
    let Some(key) = parts.pop() else {
        return false;
    };
    let key_ok = match key.as_bytes() {
        [byte] => byte.is_ascii_uppercase() || byte.is_ascii_digit(),
        [b'F', rest @ ..] => std::str::from_utf8(rest)
            .ok()
            .and_then(|n| n.parse::<u8>().ok())
            .is_some_and(|n| (1..=12).contains(&n) && !rest.starts_with(b"0")),
        _ => false,
    };
    if !key_ok || parts.is_empty() {
        return false;
    }
    let mut next = 0;
    for part in &parts {
        let Some(offset) = SHORTCUT_MODIFIERS[next..].iter().position(|m| m == part) else {
            return false;
        };
        next += offset + 1;
    }
    parts.iter().any(|part| matches!(*part, "Ctrl" | "Alt" | "Super"))
}

/// Limits on what `aftersight mcp` returns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields, default)]
pub struct McpSettings {
    /// Bundle ids removed from every MCP result. They are still captured.
    /// Meetings held in these apps are left out too.
    #[cfg_attr(feature = "openapi", schema(max_items = 512))]
    pub excluded_bundle_ids: Vec<String>,
    /// When false (the default), MCP shows "Speaker N" instead of a name the
    /// user gave a speaker. Turning it on tells the connected agent those names.
    #[cfg_attr(feature = "openapi", schema(default = false))]
    pub share_speaker_names: bool,
    /// When false (the default), MCP never returns person entities.
    /// Environment and CLI cannot turn it on.
    #[cfg_attr(feature = "openapi", schema(default = false))]
    pub share_people: bool,
    /// Return non-person entities (projects, repos, tickets, documents).
    pub share_entities: bool,
    /// Offer visual search over MCP (text results only, never images or vectors).
    pub visual_search: bool,
}

impl Default for McpSettings {
    fn default() -> Self {
        Self {
            excluded_bundle_ids: default_mcp_excluded_bundle_ids(),
            share_speaker_names: false,
            share_people: false,
            share_entities: true,
            visual_search: true,
        }
    }
}

impl McpSettings {
    /// True when `bundle_id` must not reach an MCP client.
    #[must_use]
    pub fn excludes(&self, bundle_id: &str) -> bool {
        self.excluded_bundle_ids.iter().any(|id| id == bundle_id)
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            schema_version: CURRENT_SCHEMA_VERSION,
            capture: CaptureSettings::default(),
            privacy: PrivacySettings::default(),
            retention: RetentionSettings::default(),
            api: ApiSettings::default(),
            ui: UiSettings::default(),
            mcp: McpSettings::default(),
            audio: AudioSettings::default(),
            consent: ConsentSettings::default(),
            search: SearchSettings::default(),
            llm: LlmSettings::default(),
            governor: GovernorSettings::default(),
            egress: EgressSettings::default(),
            cloud: CloudSettings::default(),
            lenses: LensSettings::default(),
            memory: MemorySettings::default(),
            vision: VisionSettings::default(),
            platform: PlatformSettings::default(),
        }
    }
}

impl Default for CaptureSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            idle_capture_interval_secs: 30,
            min_interval_ms: 1_500,
            monitors: Monitors::All,
            jpeg_quality: 70,
            max_frame_dimension: 2_560,
        }
    }
}

impl Default for PrivacySettings {
    fn default() -> Self {
        Self {
            excluded_bundle_ids: DEFAULT_EXCLUDED_BUNDLE_IDS
                .iter()
                .map(|id| (*id).to_string())
                .collect(),
            excluded_window_title_patterns: Vec::new(),
            skip_private_browsing: true,
            scrub_level: ScrubLevel::Strict,
            pause_on_screen_lock: true,
            ocr_preferred_bundle_ids: default_ocr_preferred_bundle_ids(),
            redact_existing_images: false,
        }
    }
}

impl Default for RetentionSettings {
    fn default() -> Self {
        Self { keep_days: 30, max_storage_gb: 20, shred_text_over_cap: false }
    }
}

impl Default for ApiSettings {
    fn default() -> Self {
        Self { uds_enabled: true, tcp_enabled: false, tcp_port: 47_821 }
    }
}

impl Default for UiSettings {
    fn default() -> Self {
        Self {
            launch_at_login: false,
            show_menu_bar_indicator: true,
            pause_shortcut: DEFAULT_PAUSE_SHORTCUT.to_owned(),
            mute_audio_shortcut: DEFAULT_MUTE_AUDIO_SHORTCUT.to_owned(),
        }
    }
}

impl Settings {
    /// Secure defaults for a new install.
    pub fn defaults() -> Self {
        Self::default()
    }

    /// Renders the settings file, including the note that authentication is mandatory.
    pub fn to_toml(&self) -> Result<String, ConfigError> {
        let body = toml::to_string_pretty(self).map_err(ConfigError::parse)?;
        Ok(format!("{TOML_HEADER}\n{body}"))
    }

    /// Parses TOML, migrating it to [`CURRENT_SCHEMA_VERSION`] first.
    pub fn from_toml(text: &str) -> Result<Self, ConfigError> {
        let value: toml::Value = toml::from_str(text).map_err(ConfigError::parse)?;
        let value = Migrator::migrate_current(value)?;
        Self::deserialize(value).map_err(ConfigError::parse)
    }

    /// Default bundle ids that this value does not contain.
    ///
    /// A non-empty result means the settings file removed them. Environment and
    /// CLI overrides cannot remove a default, so they cannot create this list.
    /// The daemon records it in the audit log.
    pub fn removed_default_bundle_ids(&self) -> Vec<&str> {
        DEFAULT_EXCLUDED_BUNDLE_IDS
            .iter()
            .copied()
            .filter(|id| !self.privacy.excluded_bundle_ids.iter().any(|have| have == id))
            .collect()
    }

    /// Fields where `next` captures more, retains data longer, or scrubs less.
    ///
    /// Adding an exclusion is not included. Removing one is. The names are static
    /// labels for an audit row. They are not the setting values.
    #[must_use]
    pub fn weakening_fields(&self, next: &Self) -> Vec<&'static str> {
        let mut fields = Vec::new();
        if !self.capture.enabled && next.capture.enabled {
            fields.push("capture.enabled");
        }
        if next.capture.idle_capture_interval_secs < self.capture.idle_capture_interval_secs {
            fields.push("capture.idle_capture_interval_secs");
        }
        if next.capture.min_interval_ms < self.capture.min_interval_ms {
            fields.push("capture.min_interval_ms");
        }
        if next.capture.max_frame_dimension > self.capture.max_frame_dimension {
            fields.push("capture.max_frame_dimension");
        }
        if monitors_broadened(&self.capture.monitors, &next.capture.monitors) {
            fields.push("capture.monitors");
        }
        if dropped_any(&self.privacy.excluded_bundle_ids, &next.privacy.excluded_bundle_ids) {
            fields.push("privacy.excluded_bundle_ids");
        }
        if dropped_any(&self.mcp.excluded_bundle_ids, &next.mcp.excluded_bundle_ids) {
            fields.push("mcp.excluded_bundle_ids");
        }
        if !self.mcp.share_speaker_names && next.mcp.share_speaker_names {
            fields.push("mcp.share_speaker_names");
        }
        if dropped_any(
            &self.privacy.excluded_window_title_patterns,
            &next.privacy.excluded_window_title_patterns,
        ) {
            fields.push("privacy.excluded_window_title_patterns");
        }
        if self.privacy.skip_private_browsing && !next.privacy.skip_private_browsing {
            fields.push("privacy.skip_private_browsing");
        }
        if self.privacy.scrub_level == ScrubLevel::Strict
            && next.privacy.scrub_level == ScrubLevel::Standard
        {
            fields.push("privacy.scrub_level");
        }
        if self.privacy.pause_on_screen_lock && !next.privacy.pause_on_screen_lock {
            fields.push("privacy.pause_on_screen_lock");
        }
        if added_any(&self.privacy.ocr_preferred_bundle_ids, &next.privacy.ocr_preferred_bundle_ids)
        {
            fields.push("privacy.ocr_preferred_bundle_ids");
        }
        if next.retention.keep_days > self.retention.keep_days {
            fields.push("retention.keep_days");
        }
        if next.retention.max_storage_gb > self.retention.max_storage_gb {
            fields.push("retention.max_storage_gb");
        }
        if self.retention.shred_text_over_cap && !next.retention.shred_text_over_cap {
            fields.push("retention.shred_text_over_cap");
        }
        self.phase1_weakening_fields(next, &mut fields);
        fields
    }

    fn phase1_weakening_fields(&self, next: &Self, fields: &mut Vec<&'static str>) {
        let (now, then) = (&self.audio, &next.audio);
        if !now.enabled && then.enabled {
            fields.push("audio.enabled");
        }
        if then.mode.breadth() > now.mode.breadth() {
            fields.push("audio.mode");
        }
        if devices_broadened(&now.devices, &then.devices) {
            fields.push("audio.devices");
        }
        if !now.system_audio && then.system_audio {
            fields.push("audio.system_audio");
        }
        if dropped_any(&now.excluded_bundle_ids_audio, &then.excluded_bundle_ids_audio) {
            fields.push("audio.excluded_bundle_ids_audio");
        }
        if then.keep_audio_days > now.keep_audio_days {
            fields.push("audio.keep_audio_days");
        }
        if then.effective_keep_transcripts_days(next.retention.keep_days)
            > now.effective_keep_transcripts_days(self.retention.keep_days)
        {
            fields.push("audio.keep_transcripts_days");
        }
        if self.consent.jurisdiction != next.consent.jurisdiction {
            fields.push("consent.jurisdiction");
        }
        if !self.search.semantic_enabled && next.search.semantic_enabled {
            fields.push("search.semantic_enabled");
        }
        if next.search.max_vectors > self.search.max_vectors {
            fields.push("search.max_vectors");
        }
        if !self.llm.enabled && next.llm.enabled {
            fields.push("llm.enabled");
        }
        if self.llm.ollama_url != next.llm.ollama_url {
            fields.push("llm.ollama_url");
        }
        if self.llm.model != next.llm.model || self.llm.model_digest != next.llm.model_digest {
            fields.push("llm.model");
        }
        if next.llm.max_context_tokens > self.llm.max_context_tokens {
            fields.push("llm.max_context_tokens");
        }
    }
}

fn dropped_any(previous: &[String], next: &[String]) -> bool {
    previous.iter().any(|item| !next.iter().any(|other| other == item))
}

fn added_any(previous: &[String], next: &[String]) -> bool {
    next.iter().any(|item| !previous.iter().any(|other| other == item))
}

fn devices_broadened(previous: &AudioDevices, next: &AudioDevices) -> bool {
    match (previous, next) {
        (AudioDevices::List(_), AudioDevices::Default) => true,
        (AudioDevices::List(previous), AudioDevices::List(next)) => added_any(previous, next),
        (AudioDevices::Default, _) => false,
    }
}

fn monitors_broadened(previous: &Monitors, next: &Monitors) -> bool {
    match (previous, next) {
        (Monitors::List(_), Monitors::All) => true,
        (Monitors::List(previous), Monitors::List(next)) => added_any(previous, next),
        (Monitors::All, _) => false,
    }
}

impl Serialize for Monitors {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Self::All => serializer.serialize_str("all"),
            Self::List(ids) => ids.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for Monitors {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct Visitor;

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = Monitors;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("the string \"all\" or an array of monitor ids")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                if value == "all" {
                    Ok(Monitors::All)
                } else {
                    Err(E::custom("monitors must be \"all\" or an array of ids"))
                }
            }

            fn visit_string<E>(self, value: String) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                self.visit_str(&value)
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                let mut ids = Vec::new();
                while let Some(id) = seq.next_element::<String>()? {
                    ids.push(id);
                }
                Ok(Monitors::List(ids))
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

#[cfg(test)]
mod weaken_tests {
    use super::Settings;

    #[test]
    fn adding_an_exclusion_is_stricter_and_removing_one_is_not() {
        let current = Settings::default();
        let mut stricter = current.clone();
        stricter.privacy.excluded_bundle_ids.push("com.example.extra".to_owned());
        assert!(current.weakening_fields(&stricter).is_empty());

        let mut weaker = current.clone();
        weaker.privacy.excluded_bundle_ids.pop();
        assert!(current.weakening_fields(&weaker).contains(&"privacy.excluded_bundle_ids"));
        let mut mcp_weaker = current.clone();
        mcp_weaker.mcp.excluded_bundle_ids.pop();
        assert_eq!(current.weakening_fields(&mcp_weaker), vec!["mcp.excluded_bundle_ids"]);
        let mut mcp_stricter = current.clone();
        mcp_stricter.mcp.excluded_bundle_ids.push("com.tinyspeck.slackmacgap".to_owned());
        assert!(current.weakening_fields(&mcp_stricter).is_empty());
    }
}

/// `"all"` or a list of non-empty monitor ids, matching the hand-written serde above.
#[cfg(feature = "openapi")]
impl utoipa::PartialSchema for Monitors {
    fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
        use utoipa::openapi::schema::{ArrayBuilder, ObjectBuilder, OneOfBuilder, Type};
        let all = ObjectBuilder::new()
            .schema_type(Type::String)
            .enum_values(Some(["all"]))
            .description(Some("Every attached display."));
        let id = ObjectBuilder::new().schema_type(Type::String).min_length(Some(1));
        let list =
            ArrayBuilder::new().items(id).description(Some("Only these display identifiers."));
        OneOfBuilder::new()
            .item(all)
            .item(list)
            .description(Some("Which displays to capture."))
            .into()
    }
}

#[cfg(feature = "openapi")]
impl utoipa::ToSchema for Monitors {}

#[cfg(all(test, feature = "openapi"))]
mod schema_tests {
    use std::ops::RangeInclusive;

    use utoipa::openapi::schema::Schema;
    use utoipa::openapi::RefOr;
    use utoipa::PartialSchema;

    use super::{ApiSettings, CaptureSettings, RetentionSettings};
    use crate::validate::{
        IDLE_CAPTURE_INTERVAL_RANGE, JPEG_QUALITY_RANGE, KEEP_DAYS_RANGE,
        MAX_FRAME_DIMENSION_RANGE, MAX_STORAGE_GB_RANGE, MIN_INTERVAL_MS_RANGE, TCP_PORT_RANGE,
    };

    fn bounds(schema: RefOr<Schema>, field: &str) -> (f64, f64) {
        let value = serde_json::to_value(schema).expect("schema");
        let property = &value["properties"][field];
        let read = |key: &str| property[key].as_f64().unwrap_or_else(|| panic!("{field}.{key}"));
        (read("minimum"), read("maximum"))
    }

    fn range(range: &RangeInclusive<u32>) -> (f64, f64) {
        (f64::from(*range.start()), f64::from(*range.end()))
    }

    #[test]
    fn schema_bounds_match_the_validation_ranges() {
        let capture = || CaptureSettings::schema();
        assert_eq!(
            bounds(capture(), "idle_capture_interval_secs"),
            range(&IDLE_CAPTURE_INTERVAL_RANGE)
        );
        assert_eq!(bounds(capture(), "min_interval_ms"), range(&MIN_INTERVAL_MS_RANGE));
        assert_eq!(bounds(capture(), "jpeg_quality"), range(&JPEG_QUALITY_RANGE));
        assert_eq!(bounds(capture(), "max_frame_dimension"), range(&MAX_FRAME_DIMENSION_RANGE));
        assert_eq!(bounds(RetentionSettings::schema(), "keep_days"), range(&KEEP_DAYS_RANGE));
        assert_eq!(
            bounds(RetentionSettings::schema(), "max_storage_gb"),
            range(&MAX_STORAGE_GB_RANGE)
        );
        assert_eq!(bounds(ApiSettings::schema(), "tcp_port"), range(&TCP_PORT_RANGE));
    }
}
