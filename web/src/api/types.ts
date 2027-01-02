// Mirrors moonshine-management/src/dto.rs. Keep the two in sync.

export type SessionPhase =
  | "idle"
  | "starting"
  | "streaming"
  | "client_disconnected"
  | "reconnecting"
  | "stopping"
  | "error";

export interface SessionSnapshot {
  phase: SessionPhase;
  session: SessionDetails | null;
  last_stop: LastStop | null;
}

export type SteamGameState = "launching" | "updating" | "running" | "exited";

export interface SessionDetails {
  epoch: number;
  application: { id: number; title: string };
  foreground_application: { title: string } | null;
  /** What Steam reports about the launched Steam game; absent for other apps. */
  steam_game?: { app_id: number; state: SteamGameState; since_ms: number } | null;
  client_address: string;
  started_at_ms: number;
  requested: {
    width: number;
    height: number;
    refresh_rate: number;
    hdr: boolean;
    audio_channels: number;
    audio_channel_mask: number;
  };
  video: VideoDetails | null;
  audio: AudioDetails | null;
  /** What the session streams; absent before capture runs. */
  capture?: CaptureDetails | null;
  /** The profile it runs in; absent when it runs in this PC's own account. */
  profile?: SessionProfile | null;
  /** The player still chooses the profile in the stream, or it is being started. Absent when not. */
  choosing_profile?: boolean;
}

export interface SessionProfile {
  id: string;
  name: string;
}

export interface CaptureDetails {
  /** `game` (isolated compositor) or `desktop` (the running desktop). */
  mode: string;
  mode_label: string;
  /** `isolated` or `desktop` (XDG Desktop Portal). */
  backend: string;
  render_node: string;
  /** `SDR` or `HDR`: what the captured content delivers. */
  dynamic_range: string;
  output: { width: number; height: number; refresh_millihertz: number | null } | null;
  /** `kde`, `gnome` or `other`. */
  desktop: string | null;
  current_desktop: string | null;
  /** `libei` or `none` (view-only). */
  input: string | null;
  /** `restored` or `requested`. */
  consent: string | null;
}

export interface VideoDetails {
  codec: string;
  codec_label: string;
  chroma: string;
  bit_depth: number;
  dynamic_range: string;
  transfer: string;
  primaries: string;
  matrix: string;
  range: string;
  width: number;
  height: number;
  fps: number;
  bitrate_bps: number;
  packet_size: number;
  encrypted: boolean;
  minimum_fec_packets: number;
  max_reference_frames: number;
  /** Encoder backend and GPU; null in Desktop Mode when its encoder check has no result for the format. */
  encoder: EncoderDetails | null;
  /** Parity policy and transport pacing. */
  transport: TransportDetails | null;
}

export interface TransportDetails {
  fec_mode: "off" | "fixed" | "auto" | string;
  /** The fixed percentage, or where automatic FEC starts. */
  fec_percentage: number;
  fec_min_percentage: number;
  fec_max_percentage: number;
  /** PyroWave only: `link` (sent at the wired link's burst share) or `bitrate` (spread over the frame's bitrate window). */
  pacing: "measured" | "link" | "bitrate" | string | null;
  host_link_mbps: number | null;
  client_link_mbps: number | null;
}

export interface EncoderDetails {
  /** `vulkan_video`, `vaapi`, `nvenc` or `pyrowave`. */
  backend: string;
  backend_label: string;
  gpu: string;
}

export interface AudioDetails {
  channels: number;
  channel_mask: number;
  /** GameStream high-quality surround layout (one mono Opus stream per channel). */
  high_quality: boolean;
  /** Encoded bitrate, after the packet-size limit. */
  opus_bitrate_bps: number;
  packet_duration_ms: number;
  encrypted: boolean;
  quality: "standard" | "high" | "maximum";
  opus_streams: number;
  opus_coupled_streams: number;
  sample_rate_hz: number;
  codec: "opus" | "pcm" | "ac3" | "eac3";
}

export interface LastStop {
  epoch: number;
  reason: string;
  message: string;
  unexpected: boolean;
  completed: boolean;
  at_ms: number;
  /** What ended the session, when known. */
  detail: string | null;
  /** What to do about it. */
  hint: string | null;
}

export interface ServerInfo {
  api_version: number;
  version: string;
  name: string;
  pid: number;
  started_at_ms: number;
  config_path: string;
  capabilities: {
    codecs: { id: string; label: string }[];
    hdr_advertised: boolean;
    dma_buf: boolean;
    gpu: string;
  };
  health: HealthReport | null;
  listeners: {
    address: string;
    http_port: number;
    https_port: number;
    rtsp_port: number;
    video_port: number;
    audio_port: number;
    control_port: number;
  };
  pairing_enabled: boolean;
}

export interface HealthCheck {
  name: string;
  outcome: "passed" | "warning" | "failed";
  /** What the check found. */
  message: string;
  duration_ms: number;
  id: string | null;
  /** What to change when the check did not pass. */
  hint: string | null;
  /** A failure keeps Pyroshine from starting. */
  fatal: boolean;
}

export interface HealthReport {
  all_fatal_passed: boolean;
  checks: HealthCheck[];
  checked_at_ms: number | null;
  /** From "Run checks" rather than startup. */
  rechecked: boolean;
}

/// Lets one client pair without a PIN, until it is used or expires.
export interface PairingLink {
  link: string;
  address: string;
  expires_in_ms: number;
}

export interface PendingPairing {
  client_id: string;
  /** What the client calls itself. Moonlight sends none. */
  name: string | null;
  request: string;
  requester: string;
  fingerprint: string | null;
  received_at_ms: number;
  approval_expires_in_ms: number;
  approved: boolean;
}

export interface PairingSnapshot {
  enabled: boolean;
  requests: PendingPairing[];
}

export type PairingOutcome = "paired" | "rejected" | "cancelled" | "expired" | "replaced" | "failed" | "cleared";

export interface PairingResolution {
  client_id: string;
  request: string;
  outcome: PairingOutcome;
}

/// What a paired client may do. A change must name every permission.
export interface ClientPermissions {
  launch: boolean;
  other_sessions: boolean;
  keyboard: boolean;
  pointer: boolean;
  controllers: boolean;
  microphone: boolean;
  /** Make the PC sleep, hibernate, restart or shut down. */
  power: boolean;
  /** Let new clients pair, with the PIN they show. */
  approve_devices: boolean;
  /** Run the PC commands of the configuration. */
  commands: boolean;
  /** Share the clipboard with the game's session, both ways. */
  clipboard: boolean;
}

export type ClientFrameLimit = "off" | "stream" | { fps: number };

/// Stands for the Main profile, this PC's own account, in a list of profile ids.
export const HOST_PROFILE = "@host";

/// In place of the profiles of a device that has none at all and is offered nothing. Assigning it to one ends that.
export const NO_PROFILE = "@none";

/// How a client's streams differ from the settings; `null` is as they say.
export interface ClientSettings {
  /** The most it gets of what it asks for. */
  max_bitrate_kbps: number | null;
  adaptive_bitrate: boolean | null;
  frame_limit: ClientFrameLimit | null;
  night_mode: boolean | null;
  headphone_surround: boolean | null;
  /** The id of the profile that it used last, or if it used none yet of its first; `null` is the Main profile. */
  profile: string | null;
  /** The profiles it is assigned to, by id or `HOST_PROFILE`. Empty: to none, and it has the Main profile. Only `NO_PROFILE`: it has not even that. */
  profile_choices: string[];
  /** Whether it is offered Desktop Mode. Only a device that has the Main profile ever is. */
  desktop_mode: boolean;
  stream_profile?: ClientProfile | null;
}

export type ClientDevice = "pc" | "smartphone" | "tablet" | "console" | "tv";

export type ClientFamilyPreference = "auto" | "mac_enhanced" | "qt_v_plus" | "moonlight_apple" | "void_link" | "nightjar";
export type ClientCompatibility = "auto" | "standard" | "foundation";

export interface DisplayLuminance {
  min_nits: number;
  max_nits: number;
  max_average_nits: number;
}

export interface AutoHdrTuning {
  peak_nits?: number;
  sdr_white_nits?: number;
  middle_gray_nits?: number;
  intensity_percent?: number;
  contrast_percent?: number;
  saturation_percent?: number;
}

export interface ClientProfile {
  device?: ClientDevice | null;
  auto_hdr_tuning?: AutoHdrTuning | null;
  auto_hdr_veto?: boolean;
  cursor_in_video?: boolean;
  moonlight_tvos_workaround?: boolean;
  luminance?: DisplayLuminance | null;
  family: ClientFamilyPreference;
  compatibility: ClientCompatibility;
}

export interface EffectiveClientProfile {
  auto_hdr_tuning?: AutoHdrTuning | null;
  auto_hdr_veto?: boolean;
  luminance?: { source: "manual" | "client" | "host"; limits: DisplayLuminance } | null;
  family: Exclude<ClientFamilyPreference, "auto"> | null;
  family_source: "manual" | "detected" | "unknown" | "conflicting";
  compatibility: ClientCompatibility;
}

export interface PairedClient {
  authorized_profile?: EffectiveClientProfile | null;
  legacy_moonlight_tvos_workaround?: boolean;
  fingerprint: string;
  client_ids: string[];
  label: string | null;
  paired_at_ms: number | null;
  last_seen_ms: number | null;
  last_address: string | null;
  permissions: ClientPermissions;
  settings: ClientSettings;
}

/// A settings backup as the server made it; the page only passes it on.
export interface SettingsBackup {
  created_at_ms: number;
  [part: string]: unknown;
}

/// What restoring a backup would change.
export interface RestorePlan {
  created_at_ms: number;
  /** The Pyroshine that made it. */
  server: string;
  revision: string;
  changed_paths: string[];
  /** Paired clients that change, by name. */
  clients: string[];
  /** Profiles that are added or change, by name. */
  profiles: string[];
  /** Of these, by their present names, the ones whose files the next use would delete, because they begin to empty themselves. */
  emptied_profiles: string[];
  /** Of the clients, the ones that get other profiles, or get or lose Desktop Mode. */
  reassigned_clients: string[];
  /** Clients in the backup that are not paired with this PC. */
  unknown_clients: number;
  /** Applications that become hidden or visible. */
  applications: number;
}

export interface Restored {
  /** Where the settings before the restore are kept. */
  copy: string;
  restart_required: boolean;
}

export interface ClientsSnapshot {
  clients: PairedClient[];
  legacy_client_ids: string[];
}

/// How much of this PC a profile sees: everything but the home folder, or only the system, its own
/// home folder and the folders that `profiles.extra_folders` adds.
export type ProfileView = "whole" | "short";

/// The games of the shared Steam libraries that a profile has; a list holds Steam app IDs.
export type SharedGames = "all" | "none" | number[];

/// What a change of a profile sends, complete.
export interface ProfileSettings {
  /** 1 to 40 characters; two profiles cannot have the same. */
  name: string;
  /** `#rrggbb`. */
  color: string | null;
  /** The name of a built-in icon, or `picture:` and the hash of an uploaded one. Absent: the first letter of the name. */
  icon?: string;
  view: ProfileView;
  shared_games: SharedGames;
  /** After each session in it that ended, it is reset without its games. Absent when it is not. */
  empties_itself?: boolean;
}

/// A profile to create. The server makes its id, and chooses `short` and `all` unless told.
export type NewProfile = Pick<ProfileSettings, "name"> & Partial<ProfileSettings>;

export interface Profile extends ProfileSettings {
  /** Never changes; `ClientSettings.profile` and an application's `profile` refer to it. */
  id: string;
  /** Null for a home folder from before 0.27. */
  created_at_ms: number | null;
  /** Its home folder on this PC, which its first session makes. */
  home: string;
  /** Null until measured. Loading the profiles starts that, and a `profiles` event brings it. */
  sizes: ProfileSizes | null;
  /** The devices that are assigned to it. */
  clients: ProfileClient[];
  /** What the settings always run in it. While there is any, it cannot be deleted. */
  applications: string[];
  /** A session runs in it: it can be neither reset nor deleted. */
  in_session: boolean;
  /** The player types a PIN before something starts in it. Absent when not. The PIN is never sent. */
  has_pin?: boolean;
}

export interface ProfileSizes {
  /** Settings, saves and the launchers themselves: what a reset deletes. */
  home_bytes: number;
  /** Games it installed and its changes to shared ones: what a reset keeps unless told. */
  games_bytes: number;
  /** What a copy takes at most; 0 where both profiles usually share their files on the disk. */
  copy_bytes: number;
  measured_at_ms: number;
}

export interface NewProfileCopy {
  name: string;
  /** Without one, the original's. */
  color?: string;
  /** Only what a reset would keep. */
  reset: boolean;
}

export interface ProfileCopy {
  /** The id of the profile that is copied. */
  source: string;
  /** What the new profile is called. */
  name: string;
  /** `waiting`: until a session ends. */
  state: "copying" | "waiting" | "finished" | "failed";
  done_bytes: number;
  /** 0 until it is known. */
  total_bytes: number;
  /** The new profile, once it is finished. */
  id: string | null;
  /** Files that cannot be copied: pipes, sockets, and what nobody may read. */
    left_out: number;
  /** A copy of only the games may lack some, because a folder could not be read. */
  games_left_out: boolean;
  error: string | null;
}

export interface ProfileClient {
  fingerprint: string;
  label: string | null;
  /** It used this one last. */
  current: boolean;
  /** Only in the Main profile: it is assigned to no profile, and so has this one. Absent when not. */
  by_default?: boolean;
}

/// The account that runs Pyroshine, with its own Steam and all its applications.
export interface MainProfile {
  /** The devices that have it. Only these can have Desktop Mode, unless `ClientSettings.desktop_mode` says no. */
  clients: ProfileClient[];
  /** A session runs in it, which may be Desktop Mode. */
  in_session: boolean;
  /** As `ProfileSettings.icon`. */
  icon?: string;
  /** As `Profile.has_pin`. It counts while there are other profiles. */
  has_pin?: boolean;
}

/// An icon that the server brings.
export interface BuiltinIcon {
  name: string;
  label: string;
}

export interface ProfilesSnapshot {
  /** By name, without the Main profile. */
  profiles: Profile[];
  /** Absent without other profiles: every device has it then. */
  main_profile?: MainProfile;
  /** The copy that runs, or how the last one ended until it is dismissed. Absent without one. */
  copy?: ProfileCopy | null;
  /** Why this PC cannot give profiles the shared games; null when it can or that was not checked. */
  shared_games_unavailable: string | null;
}

/// How long the profiles were played, from the session history: while a device streamed and the
/// game was not paused.
export interface PlayTimesSnapshot {
  /** The shorter period: 7 days up to now, or less if the history keeps less. */
  recent_days: number;
  /** The longer one: 30 days, or less. */
  days: number;
  /** Only those that were played in the longer period. */
  profiles: ProfilePlayTime[];
}

export interface ProfilePlayTime {
  id: string;
  recent_ms: number;
  /** In the longer period, which includes the shorter one. */
  played_ms: number;
  /** Up to three, most played first. */
  games: { title: string; played_ms: number }[];
}

/// The games that profiles can share, by title.
export interface SharedGamesSnapshot {
  games: SharedGame[];
}

export interface SharedGame {
  /** What a list in `SharedGames` holds. */
  app_id: number;
  title: string;
  size_bytes: number | null;
}

export interface StageStats {
  id: string;
  label: string;
  avg_us: number;
  p50_us: number;
  p95_us: number;
  max_us: number;
}

export type AutoHdrStatus = "inactive" | "vulkan_itm" | "true_hdr";

export interface StreamStats {
  epoch: number;
  /** Processing on the latest transmitted HDR content. */
  auto_hdr?: AutoHdrStatus;
  at_ms: number;
  window_ms: number;
  frames: number;
  fps: number;
  key_frames: number;
  encoded_bitrate_bps: number;
  wire_bitrate_bps: number;
  transport_overhead_percent: number | null;
  packets: number;
  failed_packets: number;
  discarded_packets: number;
  stale_frames_dropped: number;
  samples_dropped: number;
  stages: StageStats[];
  /** Frame pacing of the captured content; null when no frame was captured in the window. */
  capture: CaptureStats | null;
  /** The daemon's reading of the window, warnings first. */
  findings: Finding[];
  /** Capture GPU activity; null when the driver exposes no sensors. */
  gpu: GpuStats | null;
  /** Parity the frames carried and the client's loss reports; null when no frame was sampled in the window. */
  fec: FecStats | null;
  /** Round trip, socket waits, host queue drops, client requests, audio underruns. */
  network: NetworkStats | null;
}

/** Forward error correction over one window (or a span of windows in a session timeline). */
export interface FecStats {
  percent_avg: number;
  percent_min: number;
  percent_max: number;
  /** Highest percentage configured or chosen by automatic FEC. */
  requested_percent_max: number;
  data_shards: number;
  parity_shards: number;
  /** Moonlight reports only blocks that lost packets: zero means no loss was reported. */
  client_reports: number;
  client_missing_packets: number;
  client_recovered_blocks: number;
  client_unrecoverable_blocks: number;
  /** Largest share of one reported block the client lost, in percent. */
  client_worst_block_loss_percent: number;
  /** Data packets of the reported blocks; divided by `client_reports`, their average size. */
  client_block_data_packets: number;
}

/** The network around the video stream over a window (or a span, or a whole session). */
export interface NetworkStats {
  /** Round-trip time to the client (ENet's smoothed estimate at the client's pings). */
  rtt_avg_ms: number | null;
  rtt_max_ms: number | null;
  /** Times the video socket's send buffer was full and the time spent waiting; waits lose nothing. */
  socket_waits: number;
  socket_wait_ms: number;
  /** Packets the host's network queue dropped (whole interface, read every few seconds). */
  host_queue_drops: number;
  /** Keyframes and reference-frame invalidations the client asked for after losing frames. */
  idr_requests: number;
  reference_invalidations: number;
  /** Times an application's audio stream ran dry. */
  audio_underruns: number;
}

/** Capture GPU readings over one window. Each value is null when the driver does not report it. */
export interface GpuStats {
  driver: string;
  /** `sysfs` (kernel interfaces) or `nvml` (NVIDIA). */
  source: string;
  busy_percent: number | null;
  encoder_busy_percent: number | null;
  core_clock_mhz: number | null;
  memory_clock_mhz: number | null;
  temperature_c: number | null;
  hotspot_c: number | null;
  power_w: number | null;
  power_limit_w: number | null;
  vram_used_bytes: number | null;
  vram_total_bytes: number | null;
  processes: GpuProcessStats[];
}

export interface GpuProcessStats {
  role: "application" | "pyroshine";
  label: string;
  /** Busiest first; a shared engine can exceed 100 %. */
  engines: GpuEngineStats[];
  vram_bytes: number | null;
}

export interface GpuEngineStats {
  engine: string;
  class: "graphics" | "compute" | "video_encode" | "video_decode" | "video" | "copy" | "other";
  busy_percent: number;
}

export interface Finding {
  id: string;
  severity: "info" | "warning";
  title: string;
  detail: string;
  hint: string | null;
}

export interface CaptureStats {
  /** `vrr`: captured as the application presents (client VRR); `fixed`: refresh clock. */
  pacing: "vrr" | "fixed" | "mixed";
  /** New frames per second of content time; 0 when the content was static. */
  source_fps: number;
  interval_p50_us: number;
  interval_p95_us: number;
  interval_p99_us: number;
  interval_max_us: number;
  interval_stddev_us: number;
  /** Intervals differing from the previous one by more than 2 ms, in percent. */
  uneven_percent: number;
  content_age_p50_us: number;
  content_age_p95_us: number;
  /** How frames reached the encoder; null in the graphs of a stored session. */
  path: CapturePathStats | null;
}

export interface CapturePathStats {
  current: "direct" | "direct_late" | "composited" | "mixed";
  direct_frames: number;
  direct_late_frames: number;
  composited_frames: number;
  composition_reasons: { id: string; label: string; hint: string | null; frames: number }[];
}

export interface ServerEvent {
  level: "info" | "warning" | "error";
  code: string;
  message: string;
  at_ms: number;
  /** What to do about it, when something is known. */
  hint: string | null;
}

export interface Overview {
  connected: boolean;
  server: ServerInfo | null;
  session: SessionSnapshot | null;
  pairing: PairingSnapshot | null;
  clients: ClientsSnapshot | null;
  profiles: ProfilesSnapshot | null;
  stats: StreamStats | null;
  /** The result of the last update check, and its settings. */
  update: UpdateStatus | null;
  /** NVIDIA's optional TrueHDR runtime. */
  true_hdr: TrueHdrStatus | null;
  /** The web interface itself: its address and the version its files were built for, which the event stream leaves out. */
  web: { url: string | null; assets_version?: string } | null;
}

// Configuration editor.

export type ConfigValues = Record<string, unknown>;

export interface ConfigDocument {
  path: string;
  revision: string;
  writable: boolean;
  read_only_reason: string | null;
  restart_required: boolean;
  values: ConfigValues;
  defaults: ConfigValues;
}

export interface ConfigIssue {
  path: string | null;
  message: string;
}

export interface ValidationReport {
  valid: boolean;
  issues: ConfigIssue[];
  changed_paths: string[];
  restart_required: boolean;
}

export interface SaveOutcome {
  revision: string;
  changed_paths: string[];
  restart_required: boolean;
}

export interface ChoiceOption {
  value: string;
  label: string;
  description: string;
  legacy?: boolean;
}

export interface IntegerOption {
  value: number;
  label: string;
  description: string;
}

export type FieldKind =
  | { type: "text"; optional: boolean; placeholder: string | null; suggestions: string[] }
  | { type: "path"; optional: boolean; expands: boolean; directory: boolean }
  | { type: "bool" }
  | { type: "integer"; min: number; max: number; unit: string | null; optional: boolean }
  | { type: "number"; min: number; max: number; step: number; unit: string | null; optional: boolean }
  | { type: "port" }
  | { type: "choice"; options: ChoiceOption[]; unset_label: string | null }
  | { type: "integer_choice"; options: IntegerOption[]; unset_label: string | null }
  | { type: "command"; placeholders: string[] }
  | { type: "command_list" }
  | { type: "prep_command_list" }
  | { type: "named_command_list" }
  | {
      type: "path_list";
      expands: boolean;
      /** The string "auto" is a value too: Pyroshine finds the paths itself. */
      automatic?: boolean;
    }
  | { type: "text_list"; placeholder: string | null }
  | { type: "environment" }
  | { type: "applications"; item: FieldSpec[] }
  | { type: "scanners"; variants: ScannerVariant[] };

/** `list[].key` in `path` is `key` of any entry; null in `values` is "unset". */
export interface AppliesWhen {
  path: string;
  values: unknown[];
}

export interface FieldSpec {
  path: string;
  section: string;
  label: string;
  help: string;
  kind: FieldKind;
  /** Heading within the section, shared by neighbouring settings. */
  heading: string | null;
  /** The setting has an effect while any of these holds; always when empty. */
  applies_when_all?: boolean;
  applies_when: AppliesWhen[];
  advanced: boolean;
  caution: string | null;
  required: boolean;
}

export interface ScannerVariant {
  id: string;
  label: string;
  description: string;
  fields: FieldSpec[];
}

export interface SchemaSection {
  id: string;
  /** Heading of the menu's group that holds the section. */
  group: string;
  title: string;
  description: string;
}

export interface ConfigSchema {
  sections: SchemaSection[];
  fields: FieldSpec[];
}

/** API error: `{"error": {"kind", "message"}}` from the server, or a client-side failure. */
export interface UiError {
  kind:
    | "unavailable"
    | "unauthenticated"
    | "invalid_credentials"
    | "rate_limited"
    | "not_configured"
    | "csrf"
    | "cross_origin"
    | "access_denied"
    | "invalid"
    | "not_found"
    | "conflict"
    | "read_only"
    | "failed"
    | string;
  message: string;
}

// Web sign-in (`/api/v1/auth`).

export interface AuthState {
  /** An administrator password exists. */
  configured: boolean;
  /** A setup code was issued and is still valid. */
  setup_pending: boolean;
  /** The credentials file is damaged; only a reset code helps. */
  locked: string | null;
  min_password_length: number;
  authenticated: boolean;
  csrf_token: string | null;
  session: { id: string; expires_at_ms: number } | null;
  api_version: number;
}

/** A signed-in browser (`/api/v1/auth/sessions`). */
export interface WebSession {
  id: string;
  created_at_ms: number;
  last_used_at_ms: number;
  expires_at_ms: number;
  address: string;
  agent: string;
  current: boolean;
}

// Session history (`/api/v1/history`). Every value is measured on the host.

export interface HistoryEntry {
  id: number;
  epoch: number;
  application: string;
  foreground_application: string | null;
  client_address: string | null;
  client_label: string | null;
  /** The profile it ran in, by the name it had then; absent when it ran in this PC's own account. */
  profile?: SessionProfile | null;
  started_at_ms: number;
  ended_at_ms: number | null;
  requested: { width: number; height: number; refresh_rate: number; hdr: boolean } | null;
  video: {
    codec: string;
    codec_label: string;
    chroma: string;
    bit_depth: number;
    hdr: boolean;
    width: number;
    height: number;
    fps: number;
    bitrate_bps: number;
    encoder: string | null;
    gpu: string | null;
    packet_size: number | null;
    encrypted: boolean | null;
    transport: TransportDetails | null;
  } | null;
  audio_channels: number | null;
  disconnects: number;
  reconnects: number;
  events: { at_ms: number; kind: "disconnected" | "reconnected" | "video_changed" | "stopped" | string; detail: string | null }[];
  stop: { reason: string; message: string; detail: string | null; hint: string | null; unexpected: boolean } | null;
  performance: PerformanceSummary | null;
  /** Pyroshine version that recorded the session; null in records from before 0.21. */
  server_version: string | null;
  /** Statistics over time; only when one session is requested, and absent from older records. */
  timeline?: TimelinePoint[] | null;
}

/** One or more consecutive statistics windows of a session; long sessions merge neighbours. */
export interface TimelinePoint {
  at_ms: number;
  span_ms: number;
  windows: number;
  frames: number;
  fps: number;
  fps_min: number;
  source_fps: number | null;
  key_frames: number;
  encoded_bitrate_bps: number;
  wire_bitrate_bps: number;
  /** Average microseconds per stage id, including `total`. */
  stage_avg_us: Record<string, number>;
  latency_p95_us: number;
  latency_max_us: number;
  stale_frames_dropped: number;
  failed_packets: number;
  discarded_packets: number;
  composited_frames: number;
  fec: FecStats | null;
  network: NetworkStats | null;
  gpu_busy_percent: number | null;
  encoder_busy_percent: number | null;
  gpu_temperature_c: number | null;
}

export interface PerformanceSummary {
  windows: number;
  streaming_ms: number;
  frames: number;
  fps_avg: number;
  fps_min: number;
  encoded_bitrate_avg_bps: number;
  wire_bitrate_avg_bps: number;
  stale_frames_dropped: number;
  failed_packets: number;
  discarded_packets: number;
  stages: { id: string; label: string; avg_us: number; p95_max_us: number }[];
  gpu_busy_avg_percent: number | null;
  encoder_busy_avg_percent: number | null;
  gpu_temperature_max_c: number | null;
  findings: { id: string; severity: string; title: string; windows: number }[];
  key_frames: number | null;
  source_fps_avg: number | null;
  composited_percent: number | null;
  samples_dropped: number | null;
  fec: FecSummary | null;
  network: NetworkStats | null;
}

export interface FecSummary {
  percent_avg: number;
  percent_max: number;
  /** Streaming time with any parity. */
  protected_ms: number;
  client_reports: number;
  client_missing_packets: number;
  client_recovered_blocks: number;
  client_unrecoverable_blocks: number;
  windows_with_loss: number;
  windows_with_unrecoverable_loss: number;
  worst_block_loss_percent: number;
  block_data_packets_avg: number | null;
  /** Streaming time with parity at the configured maximum. */
  at_max_ms: number;
}

export interface HistoryPage {
  available: boolean;
  error: string | null;
  retention_days: number;
  max_sessions: number;
  total: number;
  entries: HistoryEntry[];
}

// Release notifications (`/api/v1/updates`).

export interface UpdateStatus {
  current_version: string;
  automatic: boolean;
  channel: "stable" | "prerelease";
  checking: boolean;
  last_checked_ms: number | null;
  last_error: string | null;
  latest: { version: string; prerelease: boolean; published_at: string | null; url: string } | null;
  update_available: boolean;
  dismissed: boolean;
  install: { kind: string; label: string; steps: string[] };
}

// NVIDIA's TrueHDR runtime, which the server downloads when asked to (`/api/v1/true-hdr`).

/** `unpacking`: the download is complete; its files are checked and unpacked. */
export type TrueHdrState = "unavailable" | "not_installed" | "downloading" | "unpacking" | "installed" | "failed";

export interface TrueHdrStatus {
  state: TrueHdrState;
  /** Why it is unavailable or failed; for an installed one, why this PC does not use it. */
  reason: string | null;
  version: string;
  download_bytes: number;
  installed_bytes: number;
  received_bytes: number;
  /** A stream loaded it, so it cannot be removed before the server restarts. */
  in_use: boolean;
  /** The administrator configured a library of their own, which is used instead. */
  custom_library: boolean;
  /** The server that the download comes from. */
  source: string;
  /** NVIDIA's terms, to accept before the download. */
  terms: { title: string; url: string }[];
}

/** A single-use token for a browser stream (`POST /api/v1/stream/token`). */
export interface StreamToken {
  token: string;
  /** The UDP port; the host is the page's own. */
  port: number;
  /** SHA-256 of the stream's self-signed certificate, for `serverCertificateHashes`. */
  certificate_hash: number[];
}

/// The application catalog, from `GET /api/v1/library` and the event `library`.
export interface LibrarySnapshot {
  generation: number;
  scanning: boolean;
  auto_refresh: boolean;
  poll_interval_secs: number;
  last_refresh_ms: number | null;
  notice: string | null;
  sources: LibrarySource[];
  applications: LibraryApplication[];
}

export type SourceStatus = "pending" | "ok" | "partial" | "failed";

export interface LibrarySource {
  scanner: number;
  kind: string;
  label: string;
  root: string;
  status: SourceStatus;
  message: string | null;
  hint: string | null;
  applications: number;
  stale_applications: number;
  last_scan_ms: number | null;
  duration_ms: number | null;
  watched: boolean;
}

export type ApplicationState = "available" | "stale" | "hidden" | "shadowed" | "duplicate";

export interface LibraryApplication {
  /** Capture mode, not the launcher origin. */
  mode: "game" | "desktop" | null;
  key: string;
  id: number;
  title: string;
  source: string;
  source_label: string;
  manual: boolean;
  scanner: number | null;
  native_id: string | null;
  state: ApplicationState;
  offered: boolean;
  state_detail: string | null;
  can_hide: boolean;
  artwork: string | null;
  command: string[];
}

export interface DesktopStatus {
  supported: boolean;
  desktop: string;
  phase: string;
  reason: string | null;
  mode: { width: number; height: number; refresh_millihertz: number } | null;
  grace_deadline_ms: number | null;
  audio_remote_only: boolean;
}
