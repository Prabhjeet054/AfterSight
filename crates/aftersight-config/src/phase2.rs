//! Phase 2 settings sections: egress, cloud, lenses, memory, vision, platform.
//!
//! Every default is the private choice: Offline mode on, no cloud provider, a
//! cloud budget of zero, unsigned lenses refused, suggestions off, people
//! hidden from MCP. Visual search is on but does nothing until the user installs
//! its model. See ADRs 0046 (egress), 0047 (cloud), 0050/0051 (lenses), 0052
//! (entities), 0053 (visual search), 0054 (suggestions).

use serde::{Deserialize, Serialize};

/// Default wasmtime fuel for one lens invocation (`lenses.default_fuel`).
///
/// Fuel is roughly one unit per WebAssembly instruction. One billion is about a
/// second of straight-line work on the reference machines, well inside the 5 s
/// default wall-clock limit, so the epoch deadline and fuel stop the same
/// runaway loop. Measured by P2-15 (ADR 0050 "As built"): one billion runs
/// out after about 0.3 s of a tight loop on the Phase 1 Mac.
pub const DEFAULT_LENS_FUEL: u64 = 1_000_000_000;

/// Default per-lens memory cap in MiB (`lenses.default_memory_mb`).
pub const DEFAULT_LENS_MEMORY_MB: u32 = 64;

/// Most entries `cloud.local_only_bundle_ids` or `cloud.local_only_hosts` may hold.
pub const MAX_LOCAL_ONLY_ENTRIES: usize = 1_024;

/// Apps whose content never goes to a cloud provider, whatever is asked.
///
/// Categories: password managers, banking and payments, health, government.
/// Identifiers are macOS bundle ids; P2-06 and P2-09 add the Windows (AUMID or
/// executable) and Linux (desktop file id) identifiers of the same apps. The
/// list is a starting point, user-editable in Settings → Privacy → Cloud.
pub const DEFAULT_LOCAL_ONLY_BUNDLE_IDS: &[&str] = &[
    // Password managers.
    "com.1password.1password",
    "com.agilebits.onepassword7",
    "com.bitwarden.desktop",
    "com.lastpass.LastPass",
    "com.dashlane.Dashlane",
    "org.keepassxc.keepassxc",
    "com.apple.Passwords",
    "com.apple.keychainaccess",
    // Health.
    "com.apple.Health",
    // Banking and payments: desktop banking apps are rare; most banking is in
    // the browser and covered by `DEFAULT_LOCAL_ONLY_HOSTS`.
    "com.apple.Wallet",
];

/// Websites whose content never goes to a cloud provider.
///
/// A leading `*.` matches the domain and every subdomain; anything else is an
/// exact host. Categories: government portals (by public suffix), password
/// manager web vaults, payments, health portals, and the largest banks. Banks
/// are too many to list; users add their own.
pub const DEFAULT_LOCAL_ONLY_HOSTS: &[&str] = &[
    // Government portals.
    "*.gov",
    "*.mil",
    "*.gov.uk",
    "*.gov.au",
    "*.gc.ca",
    "*.gov.in",
    "*.europa.eu",
    // Password manager vaults.
    "*.1password.com",
    "*.bitwarden.com",
    "*.lastpass.com",
    "*.dashlane.com",
    // Payments and banking.
    "*.paypal.com",
    "*.stripe.com",
    "*.chase.com",
    "*.bankofamerica.com",
    "*.wellsfargo.com",
    "*.citi.com",
    "*.hsbc.com",
    // Health.
    "*.mychart.com",
    "*.nhs.uk",
];

/// Network policy. Offline mode is on until the user turns it off in the app.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields, default)]
pub struct EgressSettings {
    /// When true, the broker refuses every request except a model download or
    /// an update check the user started. Environment and CLI can turn it on,
    /// never off.
    pub offline_mode: bool,
    /// An explicit proxy, or `"none"`. Proxy environment variables
    /// (`HTTPS_PROXY` and the rest) are always ignored. A proxy password lives
    /// in the credential store, never in this file.
    pub proxy: ProxySetting,
    /// Background update checks. Must be false while `offline_mode` is true;
    /// the manual "Check for updates" button is not affected.
    pub update_checks: bool,
    /// Backstop: the most request-body bytes every purpose together may send
    /// in a sliding hour. Model downloads and update checks send none.
    #[cfg_attr(feature = "openapi", schema(minimum = 1_048_576, maximum = 17_179_869_184_u64))]
    pub max_bytes_per_hour: u64,
}

/// Default `egress.max_bytes_per_hour`: 256 MiB.
pub const DEFAULT_EGRESS_BYTES_PER_HOUR: u64 = 256 * 1024 * 1024;

/// Allowed `egress.max_bytes_per_hour`: 1 MiB to 16 GiB.
pub const EGRESS_BYTES_PER_HOUR_RANGE: std::ops::RangeInclusive<u64> =
    1024 * 1024..=16 * 1024 * 1024 * 1024;

impl Default for EgressSettings {
    fn default() -> Self {
        Self {
            offline_mode: true,
            proxy: ProxySetting::default(),
            update_checks: false,
            max_bytes_per_hour: DEFAULT_EGRESS_BYTES_PER_HOUR,
        }
    }
}

/// `proxy = "none"`, or a table with `url` and `no_proxy`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(untagged)]
pub enum ProxySetting {
    /// No proxy.
    Off(ProxyOff),
    /// Connect through this proxy.
    Explicit(ExplicitProxy),
}

impl Default for ProxySetting {
    fn default() -> Self {
        Self::Off(ProxyOff::None)
    }
}

/// The literal `"none"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum ProxyOff {
    /// No proxy.
    None,
}

/// An explicit HTTP(S) proxy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ExplicitProxy {
    /// `http://host:port` or `https://host:port`. No user name or password.
    pub url: String,
    /// Hosts reached directly, without the proxy.
    #[serde(default)]
    #[cfg_attr(feature = "openapi", schema(max_items = 256))]
    pub no_proxy: Vec<String>,
}

/// Most terms in `cloud.block_list`.
pub const MAX_BLOCK_LIST_ENTRIES: usize = 1024;
/// Longest `cloud.block_list` term, in characters.
pub const MAX_BLOCK_LIST_TERM_CHARS: usize = 200;

/// Opt-in cloud providers. None is configured and the budget is zero.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields, default)]
pub struct CloudSettings {
    /// Cloud chat provider. Environment and CLI can never set one.
    pub llm_provider: CloudLlmProvider,
    /// Cloud speech-to-text provider, used only for meetings the user opts in
    /// one at a time. Environment and CLI can never set one.
    pub stt_provider: CloudSttProvider,
    /// How a request is approved by default: an exact preview each time, or a
    /// standing grant the user created in the app.
    pub approval: CloudApproval,
    /// Replace names, emails and phone numbers with stable placeholders before sending.
    pub pseudonymize: bool,
    /// Also replace organization names (legal-form names and the entity
    /// store's organizations).
    pub pseudonymize_orgs: bool,
    /// Terms that are redacted from every cloud request, matched without
    /// regard to case: project code names, client names, internal words.
    #[cfg_attr(feature = "openapi", schema(max_items = 1024))]
    pub block_list: Vec<String>,
    /// Allow meeting transcripts in cloud chat payloads.
    pub send_audio_transcripts: bool,
    /// Apps whose content is never sent to a provider.
    #[cfg_attr(feature = "openapi", schema(max_items = 1024))]
    pub local_only_bundle_ids: Vec<String>,
    /// Websites whose content is never sent to a provider. `*.example.com`
    /// matches the domain and its subdomains.
    #[cfg_attr(feature = "openapi", schema(max_items = 1024))]
    pub local_only_hosts: Vec<String>,
    /// Monthly spend cap in whole US dollars. 0 refuses every cloud request.
    #[cfg_attr(feature = "openapi", schema(maximum = 100_000))]
    pub monthly_budget_usd: u32,
}

impl Default for CloudSettings {
    fn default() -> Self {
        Self {
            llm_provider: CloudLlmProvider::None,
            stt_provider: CloudSttProvider::None,
            approval: CloudApproval::Preview,
            pseudonymize: true,
            pseudonymize_orgs: false,
            block_list: Vec::new(),
            send_audio_transcripts: false,
            local_only_bundle_ids: owned(DEFAULT_LOCAL_ONLY_BUNDLE_IDS),
            local_only_hosts: owned(DEFAULT_LOCAL_ONLY_HOSTS),
            monthly_budget_usd: 0,
        }
    }
}

impl CloudSettings {
    /// Default local-only bundle ids missing from this value.
    #[must_use]
    pub fn removed_default_local_only_bundle_ids(&self) -> Vec<&'static str> {
        DEFAULT_LOCAL_ONLY_BUNDLE_IDS
            .iter()
            .copied()
            .filter(|id| !self.local_only_bundle_ids.iter().any(|have| have == id))
            .collect()
    }
}

/// Cloud chat providers (`docs/adr/0047-redact-first-cloud.md`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum CloudLlmProvider {
    /// No cloud chat.
    #[default]
    None,
    /// Anthropic's API.
    Anthropic,
    /// OpenAI's API.
    Openai,
    /// An OpenAI-compatible HTTPS endpoint the user names.
    OpenaiCompat,
}

/// Cloud speech-to-text providers (ADR 0049, at most two at launch). Used
/// only for a meeting the user opts in from its banner.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum CloudSttProvider {
    /// No cloud speech-to-text.
    #[default]
    None,
    /// OpenAI's audio transcriptions API.
    Openai,
    /// Deepgram's pre-recorded speech-to-text API.
    Deepgram,
}

impl CloudSttProvider {
    /// The `cloud_providers.kind` of the provider: `stt_openai` or
    /// `stt_deepgram`. `None` for [`Self::None`].
    #[must_use]
    pub const fn kind(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Openai => Some("stt_openai"),
            Self::Deepgram => Some("stt_deepgram"),
        }
    }
}

/// How a cloud request is approved.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum CloudApproval {
    /// Show the exact payload and wait for the user each time.
    #[default]
    Preview,
    /// Use a matching standing grant when one exists; otherwise preview.
    Grant,
}

/// The lens runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields, default)]
pub struct LensSettings {
    /// When false, no lens runs.
    pub enabled: bool,
    /// Allow lenses not signed by Aftersight or a trusted publisher. Even then,
    /// unsigned lenses never get egress, `read:audio` or `read:people`.
    pub allow_unsigned: bool,
    /// Memory cap per lens instance, MiB.
    #[cfg_attr(feature = "openapi", schema(minimum = 16, maximum = 512))]
    pub default_memory_mb: u32,
    /// Fuel per invocation. See [`DEFAULT_LENS_FUEL`].
    #[cfg_attr(feature = "openapi", schema(minimum = 1_000_000, maximum = 50_000_000_000_u64))]
    pub default_fuel: u64,
    /// Most invocations of one lens per hour.
    #[cfg_attr(feature = "openapi", schema(minimum = 1, maximum = 3600))]
    pub max_runs_per_hour: u32,
    /// On uninstall, keep the suggestions a lens made instead of deleting
    /// them with it.
    pub keep_suggestions_on_uninstall: bool,
    /// Leave apps excluded from MCP (`mcp.excluded_bundle_ids`) out of what
    /// lenses can read, as well as the local-only apps and hosts, which are
    /// always left out. Environment and CLI can only turn it on.
    pub respect_mcp_exclusions: bool,
    /// Most suggestions one lens may add in 24 hours.
    #[cfg_attr(feature = "openapi", schema(minimum = 1, maximum = 50))]
    pub suggestions_per_day: u32,
}

impl Default for LensSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            allow_unsigned: false,
            default_memory_mb: DEFAULT_LENS_MEMORY_MB,
            default_fuel: DEFAULT_LENS_FUEL,
            max_runs_per_hour: 60,
            keep_suggestions_on_uninstall: false,
            respect_mcp_exclusions: true,
            suggestions_per_day: 5,
        }
    }
}

/// Entities, episodes and suggestions. All extraction is on the device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields, default)]
pub struct MemorySettings {
    /// Extract projects, repos, tickets, documents, sites, organizations.
    pub entities_enabled: bool,
    /// Also extract people. Turning it off deletes person entities.
    pub people_entities: bool,
    /// Group activity into episodes.
    pub episodes_enabled: bool,
    /// Episode summaries: off, or written by the local model.
    pub episode_summaries: EpisodeSummaries,
    /// Show suggestions. Off by default; environment and CLI cannot turn it on.
    pub suggestions_enabled: bool,
    /// Most suggestions shown per day.
    #[cfg_attr(feature = "openapi", schema(minimum = 1, maximum = 50))]
    pub max_suggestions_per_day: u32,
    /// OS notifications for suggestions: a generic count, or none. They never
    /// carry names or text.
    pub os_notifications: OsNotifications,
    /// No suggestions or notifications in this window, local time.
    pub quiet_hours: QuietHours,
}

impl Default for MemorySettings {
    fn default() -> Self {
        Self {
            entities_enabled: true,
            people_entities: true,
            episodes_enabled: true,
            episode_summaries: EpisodeSummaries::Off,
            suggestions_enabled: false,
            max_suggestions_per_day: 5,
            os_notifications: OsNotifications::Generic,
            quiet_hours: QuietHours::default(),
        }
    }
}

/// Who writes episode summaries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum EpisodeSummaries {
    /// Template titles only.
    #[default]
    Off,
    /// The local LLM (Ollama). Never a cloud provider.
    Local,
}

/// What an OS notification may say.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum OsNotifications {
    /// "Aftersight has N new suggestions", nothing more.
    #[default]
    Generic,
    /// No OS notifications.
    Off,
}

/// A daily quiet window, `HH:MM` local time. `start` after `end` wraps midnight.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields, default)]
pub struct QuietHours {
    /// When false, there is no quiet window.
    pub enabled: bool,
    /// Start, `HH:MM`.
    pub start: String,
    /// End, `HH:MM`.
    pub end: String,
}

impl Default for QuietHours {
    fn default() -> Self {
        Self { enabled: true, start: "22:00".to_owned(), end: "08:00".to_owned() }
    }
}

/// True for `HH:MM` with `HH` 00–23 and `MM` 00–59.
#[must_use]
pub fn valid_clock_time(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 5 || bytes[2] != b':' {
        return false;
    }
    let digits = [bytes[0], bytes[1], bytes[3], bytes[4]];
    if !digits.iter().all(u8::is_ascii_digit) {
        return false;
    }
    let hours = (digits[0] - b'0') * 10 + (digits[1] - b'0');
    let minutes = (digits[2] - b'0') * 10 + (digits[3] - b'0');
    hours < 24 && minutes < 60
}

/// Visual search over stored screenshots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields, default)]
pub struct VisionSettings {
    /// On, but nothing is indexed until the user installs the image model.
    pub enabled: bool,
    /// Index while on battery (still paused below the governor's threshold).
    pub index_on_battery: bool,
}

impl Default for VisionSettings {
    fn default() -> Self {
        Self { enabled: true, index_on_battery: false }
    }
}

/// Per-OS choices. Each OS reads only its own table.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields, default)]
pub struct PlatformSettings {
    /// Linux.
    pub linux: LinuxPlatformSettings,
    /// Windows.
    pub windows: WindowsPlatformSettings,
}

/// Linux capture backend and key storage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields, default)]
pub struct LinuxPlatformSettings {
    /// `auto` picks the portal on Wayland and X11 on X11.
    pub capture_backend: LinuxCaptureBackend,
    /// Where the master key is kept. Changing it re-wraps the key (P2-08).
    pub keystore: LinuxKeystore,
    /// X11 only: `window` grabs the focused window (default); `monitor`
    /// grabs whole monitors, refused while an excluded or private window is
    /// on one. The portal always shares whole monitors.
    pub capture_mode: LinuxCaptureMode,
    /// Wayland only: skip every capture while an excluded app has a visible
    /// window, or is running where visibility cannot be seen (GNOME shows
    /// only apps with accessibility support). Off: only the focused app is
    /// checked.
    pub skip_while_excluded_visible: bool,
}

impl Default for LinuxPlatformSettings {
    fn default() -> Self {
        Self {
            capture_backend: LinuxCaptureBackend::default(),
            keystore: LinuxKeystore::default(),
            capture_mode: LinuxCaptureMode::default(),
            skip_while_excluded_visible: true,
        }
    }
}

/// What the X11 backend grabs (ADR 0045).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum LinuxCaptureMode {
    /// The focused window only (XComposite).
    #[default]
    Window,
    /// Whole monitors (the root window).
    Monitor,
}

/// Linux screen capture backend (`docs/adr/0045-linux-capture-wayland-x11.md`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum LinuxCaptureBackend {
    /// Portal on Wayland, X11 on X11.
    #[default]
    Auto,
    /// xdg-desktop-portal ScreenCast with PipeWire.
    Portal,
    /// X11 (no isolation between clients).
    X11,
}

/// Linux master-key storage (`docs/adr/0043-linux-keystore-and-passphrase-mode.md`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum LinuxKeystore {
    /// The desktop keyring through the Secret Service API.
    #[default]
    SecretService,
    /// A passphrase typed after each login wraps the key.
    Passphrase,
}

/// Windows capture scope, remote sessions and logon start.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields, default)]
pub struct WindowsPlatformSettings {
    /// `window` captures only the foreground window.
    pub capture_mode: WindowsCaptureMode,
    /// Pause capture while the session is a Remote Desktop session (on by
    /// default: the remote viewer, not the PC's owner, is at the screen).
    pub pause_on_remote_session: bool,
    /// How the daemon starts at logon. Never a Windows service.
    pub autostart: WindowsAutostart,
}

impl Default for WindowsPlatformSettings {
    fn default() -> Self {
        Self {
            capture_mode: WindowsCaptureMode::default(),
            pause_on_remote_session: true,
            autostart: WindowsAutostart::default(),
        }
    }
}

/// How the daemon starts at logon on Windows (`docs/adr/0042-windows-keystore.md`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum WindowsAutostart {
    /// A value in the per-user `HKCU\...\Run` key.
    #[default]
    RunKey,
    /// A Task Scheduler logon task for this user, least privilege.
    LogonTask,
}

/// Windows capture scope (`docs/adr/0044-windows-capture-api.md`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum WindowsCaptureMode {
    /// The foreground window only.
    #[default]
    Window,
    /// Whole monitors; skipped while an excluded window is visible.
    Monitor,
}

/// True for a proxy URL this build accepts: `http` or `https`, a host, an
/// optional port, nothing else. Credentials in the URL are refused.
#[must_use]
pub fn valid_proxy_url(url: &str) -> bool {
    let rest = if let Some(rest) = url.strip_prefix("http://") {
        rest
    } else if let Some(rest) = url.strip_prefix("https://") {
        rest
    } else {
        return false;
    };
    let authority = rest.strip_suffix('/').unwrap_or(rest);
    if authority.is_empty()
        || authority.len() > 255
        || authority.contains(['@', '/', '?', '#', ' ', '\\'])
    {
        return false;
    }
    authority
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | ':' | '[' | ']'))
}

/// True for a `local_only_hosts` entry: a host name, optionally prefixed `*.`.
#[must_use]
pub fn valid_host_pattern(pattern: &str) -> bool {
    let host = pattern.strip_prefix("*.").unwrap_or(pattern);
    !host.is_empty()
        && host.len() <= 253
        && !host.starts_with('.')
        && !host.ends_with('.')
        && host.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '.' || ch == '-')
}

fn owned(list: &[&str]) -> Vec<String> {
    list.iter().map(|item| (*item).to_owned()).collect()
}
