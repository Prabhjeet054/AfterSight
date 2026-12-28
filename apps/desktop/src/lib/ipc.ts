// The only path from the UI to the daemon: the app's own Tauri commands.
// Each wrapper matches a command in src-tauri/src/commands.rs. Bearer tokens
// never reach this side; the Rust process holds them.
//
// The backend is swappable so the UI runs in a plain browser against fixture
// data (`VITE_MOCK=1`, see src/mock) and in component tests.

import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

export type TrayState = "recording" | "paused" | "degraded" | "faulted";

/** The audio part of the menu-bar icon: `live` shows the waveform badge. */
export type TrayAudio = "off" | "live" | "muted";

/** Offline mode and "Stop all network activity", as the tray shows them. */
export type TrayNetwork = "unknown" | "offline" | "online" | "stopped";

export interface Status {
  readonly state: TrayState;
  readonly reason: string;
  readonly paused: boolean;
  readonly paused_until: number | null;
  readonly audio: TrayAudio;
  /** The meeting in progress, when the tray reports one. */
  readonly meeting?: number | null;
  /** Offline mode and the kill switch (P2-11). The Network panel is Prompt 27. */
  readonly network?: TrayNetwork;
}

export interface SearchHit {
  readonly frame_id: number;
  readonly ts: number;
  readonly app: string;
  readonly window_title: string | null;
  readonly snippet: string;
  readonly rank: number;
  /** `frame` on a hybrid page. Absent on the timeline. */
  readonly source?: string;
  /** `keyword`, `semantic`, or both. Empty on the timeline. */
  readonly matched_by?: readonly string[];
}

export interface TranscriptHit {
  readonly id: number;
  readonly start_ts: number;
  readonly end_ts: number;
  readonly meeting: number | null;
  readonly chunk: number | null;
  readonly snippet: string;
  readonly rank: number;
  readonly speaker: { readonly id: number; readonly label: string } | null;
}

export interface SearchPage {
  readonly untrusted: true;
  readonly hits: readonly SearchHit[];
  readonly transcripts?: readonly TranscriptHit[];
  readonly next: string | null;
  readonly mode?: string;
  /** `semantic_unavailable` means the page is keyword-only. */
  readonly degraded?: string;
}

export interface SearchRequest {
  readonly q: string;
  readonly app?: string;
  readonly from?: number;
  readonly to?: number;
  readonly limit?: number;
  readonly cursor?: string;
  /** `keyword`, `semantic`, or `hybrid`. */
  readonly mode?: "keyword" | "semantic" | "hybrid";
  /** `screen`, `audio`, or `screen,audio`. */
  readonly sources?: "screen" | "audio" | "screen,audio";
}

export interface Frame {
  readonly id: number;
  readonly ts: number;
  readonly monitor_id: number;
  readonly app: string;
  readonly bundle_id: string;
  readonly window_title: string | null;
  readonly url: string | null;
  readonly text: string;
  readonly text_source: "ax" | "ocr" | "none";
  readonly redaction_count: number;
}

export interface FrameResponse {
  readonly untrusted: true;
  readonly frame: Frame;
}

/** One stored text box, normalized to the image (ADR 0028). */
export interface TextBox {
  readonly x: number;
  readonly y: number;
  readonly w: number;
  readonly h: number;
  readonly text: string;
  readonly redacted: boolean;
}

export interface FrameBoxes {
  readonly untrusted: true;
  readonly frame_id: number;
  readonly boxes: readonly TextBox[];
}

export interface AppCount {
  readonly bundle_id: string;
  readonly name: string;
  readonly frames: number;
}

export interface PauseState {
  readonly paused: boolean;
  readonly until: number | null;
}

export interface DesktopSettings {
  readonly capture_enabled: boolean;
  readonly excluded_bundle_ids: readonly string[];
  readonly default_excluded_bundle_ids: readonly string[];
  readonly pause_shortcut: string;
  readonly mute_audio_shortcut: string;
  readonly excluded_bundle_ids_audio: readonly string[];
  readonly keep_audio_days: number;
  readonly keep_days: number;
  readonly system_audio: boolean;
  readonly remember_speakers: boolean;
  readonly biometric_notice_version: number;
  /** `default` or `selected`. Device hashes are not sent to the window. */
  readonly devices: "default" | "selected";
}

export interface PermissionGrants {
  readonly screen_recording: boolean;
  readonly accessibility: boolean;
}

export type PermissionKind = "screen_recording" | "accessibility";

export type TestCaptureReason =
  | "no_screen_recording"
  | "paused"
  | "locked"
  | "excluded"
  | "private_window"
  | "secure_field"
  | "protected"
  | "secret"
  | "disk"
  | "busy"
  | "timeout"
  | "error";

export interface TestCapture {
  readonly outcome: "stored" | "skipped" | "failed";
  readonly frame_id: number | null;
  readonly reason: TestCaptureReason | null;
}

export type ServiceStatus = "not_registered" | "enabled" | "requires_approval" | "not_found";

export interface DaemonStatus {
  readonly service: ServiceStatus;
  readonly reachable: boolean;
}

export type Link =
  | "screen_recording_settings"
  | "accessibility_settings"
  | "microphone_settings"
  | "audio_law"
  | "privacy_policy"
  | "project"
  | "ollama";

export type ErrorCode =
  | "invalid_input"
  | "daemon_unavailable"
  | "denied"
  | "unauthorized"
  | "forbidden"
  | "not_found"
  | "needs_confirmation"
  | "busy"
  | "rejected"
  | "protocol"
  | "service";

/** A command failure: a stable code and a sentence to show. */
export class CommandError extends Error {
  readonly code: ErrorCode;

  constructor(code: ErrorCode, message: string) {
    super(message);
    this.name = "CommandError";
    this.code = code;
  }
}

function isErrorShape(value: unknown): value is { code: ErrorCode; message: string } {
  return (
    typeof value === "object" &&
    value !== null &&
    typeof (value as { code?: unknown }).code === "string" &&
    typeof (value as { message?: unknown }).message === "string"
  );
}

/** What the UI needs from its host: commands, events, and frame image URLs. */
export interface Backend {
  invoke: (command: string, args?: Record<string, unknown>) => Promise<unknown>;
  listen: (event: string, handler: (payload: unknown) => void) => Promise<() => void>;
  frameUrl: (id: number) => string;
}

const tauri: Backend = {
  invoke: (command, args) => invoke(command, args),
  listen: (event, handler) =>
    listen<unknown>(event, (message) => {
      handler(message.payload);
    }),
  frameUrl: (id) => `aftersight-frame://localhost/${id}`,
};

let backend: Backend = tauri;

/** Replaces the backend and returns the previous one: mock mode and tests only. */
export function setBackend(next: Backend): Backend {
  const previous = backend;
  backend = next;
  return previous;
}

/** Subscribes to an app event; resolves to the unsubscribe function. */
export function onEvent(
  event: "health" | "confirm-forget" | "confirm-dont-record" | "chat-stream" | "model-install",
  handler: (payload: unknown) => void,
) {
  return backend.listen(event, handler);
}

async function call<T>(command: string, args?: Record<string, unknown>): Promise<T> {
  try {
    return (await backend.invoke(command, args)) as T;
  } catch (error: unknown) {
    if (isErrorShape(error)) {
      throw new CommandError(error.code, error.message);
    }
    throw new CommandError("protocol", "The app could not complete that request.");
  }
}

export type AudioMode = "meetings_only" | "always" | "mic_only";
export type ConsentRule = "one_party" | "all_party";
export type MeetingNoticeLevel = "by_jurisdiction" | "always_ask";
export type MicGrant = "authorized" | "not_determined" | "denied" | "restricted";
export type SystemAudioGrant = "unsupported" | "not_requested" | "requested";
export type AudioPermissionKind = "microphone" | "system_audio";
export type ModelsState = "missing" | "installing" | "ready" | "failed";
export type MeetingDecision = "recording_ok" | "dont_record";

export interface Jurisdiction {
  readonly code: string;
  readonly name: string;
  readonly rule: ConsentRule;
}

export interface JurisdictionList {
  readonly notice_version: number;
  readonly always_mode_version: number;
  readonly consent_message: string;
  readonly jurisdictions: readonly Jurisdiction[];
}

export interface AudioConsentWindow {
  readonly jurisdiction: string;
  readonly rule: ConsentRule;
  readonly mode: AudioMode;
  readonly expires_at: number;
}

export interface AudioGrants {
  readonly microphone: MicGrant;
  readonly system_audio: SystemAudioGrant;
}

export interface CurrentMeeting {
  readonly id: number;
  readonly notice_required: boolean;
  readonly consented: boolean;
}

/** A speech-to-text provider, as the meeting banner names it (P2-14). */
export interface CloudSttProviderInfo {
  readonly id: number;
  readonly kind: "stt_openai" | "stt_deepgram";
  readonly name: string;
}

/** Cloud speech to text for the meeting in progress (P2-14). */
export interface MeetingCloudStt {
  readonly meeting: number;
  readonly provider: CloudSttProviderInfo | null;
  readonly enabled: boolean;
  readonly available: boolean;
  readonly unavailable: string | null;
  readonly warning_acknowledged: boolean;
  readonly warning: string | null;
  readonly consent_message: string | null;
}

export interface AudioStatus {
  readonly enabled: boolean;
  readonly mode: AudioMode;
  readonly jurisdiction: string;
  readonly rule: ConsentRule;
  readonly meeting_notice: MeetingNoticeLevel;
  readonly muted: boolean;
  readonly recording_possible: boolean;
  readonly models: ModelsState;
  readonly consent_window: AudioConsentWindow | null;
  readonly meeting: CurrentMeeting | null;
  /** `null` without a meeting, and always in a local-only build. */
  readonly cloud_stt: MeetingCloudStt | null;
}

export interface AudioConsent {
  readonly jurisdiction: string;
  readonly mode: AudioMode;
  readonly understood: boolean;
  readonly textVersion: number;
  readonly confirmAlways: boolean;
}

export interface MuteState {
  readonly muted: boolean;
  readonly at: number;
  /** When a timed mute ends by itself; null for a mute until undone. */
  readonly until: number | null;
}

export interface MeetingDecisionResult {
  readonly meeting: number;
  readonly deleted_chunks: number;
  readonly deleted_transcripts: number;
  readonly shredded_segments: number;
}

export interface MeetingSummary {
  readonly id: number;
  readonly app_bundle_id: string | null;
  readonly title: string | null;
  readonly started_at: number;
  readonly ended_at: number | null;
  readonly reason: string;
  readonly transcripts: number;
}

export interface MeetingPage {
  readonly untrusted: true;
  readonly meetings: readonly MeetingSummary[];
}

export interface MeetingTurn {
  readonly id: number;
  readonly start_ts: number;
  readonly end_ts: number;
  readonly text: string;
  readonly speaker_id: number | null;
  readonly speaker_label: string;
  readonly chunk: number | null;
}

export interface SpeakerCard {
  readonly id: number;
  readonly label: string;
  readonly named: boolean;
  readonly is_self: boolean;
  readonly source: string;
  readonly remembered: boolean;
}

export interface MeetingView {
  readonly untrusted: true;
  readonly meeting: MeetingSummary;
  readonly turns: readonly MeetingTurn[];
  readonly speakers: readonly SpeakerCard[];
}

export interface AudioPreview {
  readonly seconds: number;
  readonly text: string;
}

export interface ConsentAck {
  readonly id: number;
  readonly kind: string;
  readonly jurisdiction: string;
  readonly text_version: number;
  readonly acked_at: number;
}

export interface ConsentAckList {
  readonly acks: readonly ConsentAck[];
}

export interface AudioSettingsUpdate {
  readonly keep_audio_days?: number;
  readonly system_audio?: boolean;
  readonly remember_speakers?: boolean;
  readonly acknowledge_biometric?: boolean;
  readonly devices?: "default";
  readonly confirm_weaken?: boolean;
}

export interface ChatSessionSummary {
  readonly id: number;
  readonly created_at: number;
  readonly title: string | null;
  readonly model: string;
  readonly messages: number;
  readonly last_message_at: number | null;
}

export interface ChatSessionList {
  readonly sessions: readonly ChatSessionSummary[];
}

export interface ChatCitation {
  readonly id: string;
  readonly kind: string;
  readonly source_id: number;
  readonly ts?: number;
}

export interface ChatMessage {
  readonly id: number;
  readonly role: string;
  readonly text: string | null;
  readonly withheld: boolean;
  readonly citations: readonly ChatCitation[];
  readonly sources_forgotten: boolean;
  readonly grounded: boolean | null;
  readonly created_at: number;
}

export interface ChatSessionDetail {
  readonly untrusted: true;
  readonly session: ChatSessionSummary;
  readonly messages: readonly ChatMessage[];
}

export interface ChatDone {
  readonly untrusted: true;
  readonly question_id: number;
  readonly message_id: number;
  readonly text: string;
  readonly grounded: boolean;
  readonly not_found: boolean;
  readonly truncated: boolean;
  readonly sources_forgotten: boolean;
  readonly invalid_citations: number;
  readonly links_neutralized: number;
  readonly redactions: number;
}

export interface AskAnswer {
  readonly session_id: number;
  readonly model: string;
  readonly done: ChatDone;
}

export interface AskRequest {
  readonly session_id?: number;
  readonly question: string;
  readonly utc_offset_minutes: number;
}

export type ChatStreamUpdate =
  | { readonly event: "token"; readonly text: string }
  | { readonly event: "citation"; readonly id: string; readonly kind: string; readonly source_id: number; readonly ts?: number | null };

export interface ModelCard {
  readonly id: string;
  readonly kind: string;
  readonly version: string;
  readonly licence: string;
  readonly licence_allowed: boolean;
  readonly min_ram_mb: number;
  readonly size_bytes: number;
  readonly installed: boolean;
}

export interface LlmModel {
  readonly name: string;
  readonly digest: string;
  readonly size: number;
  readonly family?: string;
  readonly parameter_size?: string;
  readonly quantization?: string;
}

export interface ModelInstallEvent {
  readonly phase: string;
  readonly done_bytes: number;
  readonly total_bytes: number;
  readonly code?: string;
  readonly message?: string;
}

export interface SearchSettingsView {
  readonly semantic_enabled: boolean;
  readonly embed_model: string;
  readonly max_vectors: number;
  readonly index: IndexProgress | null;
}

export interface SearchSettingsUpdate {
  readonly semantic_enabled: boolean;
  readonly embed_model: string;
  readonly max_vectors: number;
  readonly confirm_weaken: boolean;
}

export interface LlmCheck {
  readonly ok: boolean;
  readonly detail: string;
}

export const ipc = {
  status: () => call<Status>("get_status"),
  search: (request: SearchRequest) => call<SearchPage>("search", { request }),
  timeline: (request: SearchRequest) => call<SearchPage>("timeline", { request }),
  frame: (id: number) => call<FrameResponse>("get_frame", { id }),
  /** Development builds only: the command refuses in a release build. */
  frameBoxes: (id: number) => call<FrameBoxes>("get_frame_boxes", { id }),
  apps: () => call<{ untrusted: true; apps: readonly AppCount[] }>("list_apps"),
  pause: (minutes: number | null) => call<PauseState>("pause", { minutes }),
  resume: () => call<PauseState>("resume"),
  forgetLast: (minutes: number) => call<{ frames_removed: number }>("forget_last", { minutes }),
  settings: () => call<DesktopSettings>("get_settings"),
  setExcludedApps: (bundleIds: readonly string[], confirmWeaken: boolean) =>
    call<DesktopSettings>("set_excluded_apps", { bundleIds, confirmWeaken }),
  setPauseShortcut: (shortcut: string) =>
    call<DesktopSettings>("set_pause_shortcut", { shortcut }),
  permissions: () => call<PermissionGrants>("get_permissions"),
  requestPermission: (kind: PermissionKind) =>
    call<PermissionGrants>("request_permission", { kind }),
  testCapture: () => call<TestCapture>("run_test_capture"),
  enableCapture: () => call<Status>("enable_capture"),
  daemonStatus: () => call<DaemonStatus>("daemon_status"),
  startDaemon: () => call<DaemonStatus>("start_daemon"),
  stopDaemon: () => call<DaemonStatus>("stop_daemon"),
  openLoginItems: () => call<null>("open_login_items"),
  openLink: (link: Link) => call<null>("open_link", { link }),
  health: () => call<Health>("get_health"),
  timelineDay: (from: number, to: number) => call<DayIndex>("timeline_day", { from, to }),
  forgetRange: (from: number, to: number) =>
    call<{ frames_removed: number }>("forget_range", { from, to }),
  storage: () => call<Storage>("get_storage"),
  tokens: () => call<TokenList>("list_tokens"),
  revokeToken: (id: number) => call<{ revoked: boolean }>("revoke_token", { id }),
  privacy: () => call<PrivacySettings>("get_privacy"),
  updatePrivacy: (update: PrivacyUpdate, confirmWeaken: boolean) =>
    call<PrivacySettings>("update_privacy", { update, confirmWeaken }),
  appCatalog: () => call<readonly CatalogApp[]>("app_catalog"),
  deleteAllData: (confirm: string, removeModels: boolean) =>
    call<DeletedAll>("delete_all_data", { confirm, removeModels }),
  exportHistory: (from: number, to: number, out: string, includeAudio: boolean) =>
    call<{ audit_id: number; transcripts: number; audio: number; frames: number }>("export_history", {
      from,
      to,
      out,
      includeAudio,
    }),
  checkForUpdate: () => call<UpdateInfo>("check_for_update"),
  installUpdate: (version: string) => call<null>("install_update", { version }),
  setMuteShortcut: (shortcut: string) =>
    call<DesktopSettings>("set_mute_shortcut", { shortcut }),
  setAudioExclusions: (bundleIds: readonly string[], confirmWeaken: boolean) =>
    call<DesktopSettings>("set_audio_exclusions", { bundleIds, confirmWeaken }),
  audioStatus: () => call<AudioStatus>("audio_status"),
  audioJurisdictions: () => call<JurisdictionList>("audio_jurisdictions"),
  audioConsent: (consent: AudioConsent) =>
    call<AudioConsentWindow>("audio_consent", {
      jurisdiction: consent.jurisdiction,
      mode: consent.mode,
      understood: consent.understood,
      textVersion: consent.textVersion,
      confirmAlways: consent.confirmAlways,
    }),
  audioPermissions: () => call<AudioGrants>("audio_permissions"),
  audioRequestPermission: (kind: AudioPermissionKind) =>
    call<AudioGrants>("audio_request_permission", { kind }),
  audioInstallModels: () => call<AudioStatus>("audio_install_models"),
  audioEnable: () => call<AudioStatus>("audio_enable"),
  audioDisable: () => call<AudioStatus>("audio_disable"),
  audioSetMode: (mode: AudioMode, confirmAlways: boolean) =>
    call<AudioStatus>("audio_set_mode", { mode, confirmAlways }),
  audioSetJurisdiction: (jurisdiction: string, understood: boolean, textVersion: number) =>
    call<AudioStatus>("audio_set_jurisdiction", { jurisdiction, understood, textVersion }),
  audioSetMeetingNotice: (level: MeetingNoticeLevel) =>
    call<AudioStatus>("audio_set_meeting_notice", { level }),
  audioMute: (muted: boolean) => call<MuteState>("audio_mute", { muted }),
  meetingDecision: (decision: MeetingDecision) =>
    call<MeetingDecisionResult>("meeting_decision", { decision }),
  meetingCloudStt: (meeting: number, enabled: boolean, warningAcknowledged: boolean) =>
    call<MeetingCloudStt>("meeting_cloud_stt", { meeting, enabled, warningAcknowledged }),
  listMeetings: (from: number, to: number) => call<MeetingPage>("list_meetings", { from, to }),
  getMeeting: (id: number) => call<MeetingView>("get_meeting", { id }),
  forgetMeeting: (id: number, confirm: boolean) =>
    call<MeetingDecisionResult>("forget_meeting", { id, confirm }),
  renameSpeaker: (id: number, label: string) =>
    call<{ id: number; label: string | null }>("rename_speaker", { id, label }),
  mergeSpeakers: (keep: number, merge: number) =>
    call<{ keep: number; merged: number }>("merge_speakers", { keep, merge }),
  audioPreview: () => call<AudioPreview>("audio_preview"),
  listConsentAcks: () => call<ConsentAckList>("list_consent_acks"),
  updateAudioSettings: (update: AudioSettingsUpdate) =>
    call<DesktopSettings>("update_audio_settings", { update }),
  listChatSessions: () => call<ChatSessionList>("list_chat_sessions"),
  openChatSession: (id: number) => call<ChatSessionDetail>("open_chat_session", { id }),
  deleteChatSession: (id: number) => call<{ id: number; deleted: boolean }>("delete_chat_session", { id }),
  deleteChatHistory: () => call<{ sessions_deleted: number }>("delete_chat_history"),
  askChat: (request: AskRequest) => call<AskAnswer>("ask_chat", { request }),
  cancelAsk: () => call<null>("cancel_ask"),
  listModels: () => call<{ models: readonly ModelCard[] }>("list_models"),
  installModel: (id: string) => call<null>("install_model", { id }),
  removeModel: (id: string) => call<{ removed: boolean }>("remove_model", { id }),
  listLlmModels: () => call<{ models: readonly LlmModel[] }>("list_llm_models"),
  selectLlmModel: (name: string, digest: string) =>
    call<{ name: string; digest: string }>("select_llm_model", { choice: { name, digest } }),
  checkLlm: () => call<LlmCheck>("check_llm"),
  searchSettings: () => call<SearchSettingsView>("get_search_settings"),
  updateSearchSettings: (update: SearchSettingsUpdate) =>
    call<SearchSettingsView>("update_search_settings", { update }),
  rebuildIndex: () => call<{ chunks_removed: number; rebuilding: boolean }>("rebuild_index"),
} as const;

/** URL of one decrypted audio chunk, served by `aftersight-audio`. For `<audio src>` only. */
export function audioChunkUrl(id: number): string {
  if (!Number.isSafeInteger(id) || id <= 0) {
    throw new CommandError("invalid_input", "The chunk id must be a positive integer.");
  }
  return `aftersight-audio://localhost/${id}`;
}

/** URL of a frame image, served by the app's `aftersight-frame` protocol. */
export function frameImageUrl(id: number): string {
  if (!Number.isSafeInteger(id) || id <= 0) {
    throw new CommandError("invalid_input", "The frame id must be a positive integer.");
  }
  return backend.frameUrl(id);
}

export type HealthState = "stopped" | "starting" | "running" | "paused" | "degraded" | "faulted";

export type HealthReason =
  | "stalled"
  | "disk_low"
  | "disk_full"
  | "db_fault"
  | "crash_loop"
  | "permission_revoked"
  | "no_ax"
  | "capture_wedge"
  | "no_ocr_language"
  | "key_unavailable"
  | "stt_fallback";

export interface Health {
  readonly state: HealthState;
  readonly reasons: readonly HealthReason[];
  readonly last_frame_persisted_at: number | null;
  readonly last_trigger_at: number | null;
  readonly disk_free_bytes: number | null;
  readonly db_ok: boolean;
  readonly permissions: PermissionGrants;
  readonly recovery: string | null;
  readonly healthy: boolean;
  readonly pause: PauseState;
  readonly metrics: {
    readonly frames_captured: number;
    readonly frames_skipped_same: number;
    readonly frames_dropped_backpressure: number;
    readonly ocr_runs: number;
    readonly scrub_hits: number;
    readonly db_write_errors: number;
    /** Indexed by skip reason; see SKIP_REASONS in lib/status.ts. */
    readonly gate_skips: readonly number[];
  };
  /** The semantic index; null until the daemon reports it. Counts only. */
  readonly index: IndexProgress | null;
  readonly audio?: HealthAudio;
  readonly governor?: HealthGovernor;
  readonly llm?: HealthLlm;
  /** The platform section; absent from older daemons. */
  readonly platform?: HealthPlatform | null;
}

/** Which capture path runs, and facts the user should know about it. */
export interface HealthPlatform {
  readonly os: string;
  /** `sck`, `wgc`, `portal` or `x11`; null when none can run. */
  readonly capture_backend: string | null;
  readonly notices: readonly string[];
  /** First start on this backend: show the notices once, prominently. */
  readonly new_backend: boolean;
}

export interface HealthAudioDevice {
  readonly kind: string;
  readonly state: string;
  readonly reason: string | null;
  readonly last_chunk_age_ms: number | null;
  readonly last_buffer_age_ms: number | null;
}

export interface HealthAudio {
  readonly state: string;
  readonly reasons: readonly string[];
  readonly mode: string;
  readonly devices: readonly HealthAudioDevice[];
  readonly transcribe_backlog: number;
  readonly transcribe_lag_ms: number | null;
}

export interface HealthGovernor {
  readonly power: string;
  readonly battery_percent: number | null;
  readonly low_power_mode: boolean;
  readonly thermal: string;
  readonly shed_level: number;
  readonly stt: string;
  readonly embed: boolean;
  readonly max_ml_cores: number;
  readonly cores_in_use: number;
  readonly reasons: readonly string[];
}

export interface HealthLlm {
  readonly state: string;
  readonly model: string | null;
  readonly reason: string | null;
}

export interface IndexProgress {
  readonly indexed: number;
  readonly total: number;
  readonly pending: number;
  /** Oldest chunks whose vectors were dropped to stay under max_vectors. */
  readonly capped: number;
  readonly refused: number;
  readonly sources_waiting: number;
  readonly max_vectors: number;
  readonly model: string | null;
  readonly next_model: string | null;
  readonly next_indexed: number;
  readonly running: boolean;
  /** Age of the oldest chunk waiting for a vector, milliseconds. */
  readonly lag_ms?: number | null;
  readonly paused?: boolean;
  readonly lagging?: boolean;
  readonly reason?: string | null;
}

/** One frame of a day index: enough for the scrubber and the filmstrip. */
export interface DayFrame {
  readonly id: number;
  readonly ts: number;
  readonly app: string;
  readonly title: string | null;
}

export interface DayIndex {
  /** Oldest first. */
  readonly frames: readonly DayFrame[];
  /** More than 20,000 frames: the newest were kept. */
  readonly truncated: boolean;
}

export interface Storage {
  readonly used_bytes: number;
  readonly media_bytes: number;
  readonly cap_bytes: number;
  readonly disk_free_bytes: number | null;
  readonly partial: boolean;
}

export interface TokenSummary {
  readonly id: number;
  readonly name: string;
  readonly scope: string;
  readonly created_at: number;
  readonly last_used_at: number | null;
}

export interface TokenList {
  readonly tokens: readonly TokenSummary[];
}

export type ScrubLevel = "strict" | "standard";

export interface PrivacySettings {
  readonly excluded_bundle_ids: readonly string[];
  readonly default_excluded_bundle_ids: readonly string[];
  readonly excluded_window_title_patterns: readonly string[];
  readonly scrub_level: ScrubLevel;
  readonly skip_private_browsing: boolean;
  readonly keep_days: number;
  readonly max_storage_gb: number;
  readonly mcp_excluded_bundle_ids: readonly string[];
  readonly default_mcp_excluded_bundle_ids: readonly string[];
}

export interface PrivacyUpdate {
  readonly excluded_bundle_ids?: readonly string[];
  readonly excluded_window_title_patterns?: readonly string[];
  readonly scrub_level?: ScrubLevel;
  readonly skip_private_browsing?: boolean;
  readonly keep_days?: number;
  readonly max_storage_gb?: number;
  readonly mcp_excluded_bundle_ids?: readonly string[];
}

export interface CatalogApp {
  readonly bundle_id: string;
  readonly name: string;
  readonly running: boolean;
  readonly installed: boolean;
}

/** `check_for_update`. `notes` come from the release manifest: plain text only. */
export interface UpdateInfo {
  readonly available: boolean;
  readonly current: string;
  readonly version: string | null;
  readonly date: string | null;
  readonly notes: string | null;
}

export interface DeletedAll {
  readonly key_destroyed: boolean;
  readonly files_removed: boolean;
  readonly restarting: boolean;
}

/** The phrase "Delete all data" asks the user to type. */
export const DELETE_ALL_PHRASE = "delete all data";
