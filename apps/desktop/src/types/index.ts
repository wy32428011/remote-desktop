export type NavTab =
  | "home"
  | "devices"
  | "session"
  | "files"
  | "history"
  | "diagnostics"
  | "security"
  | "settings";

export type NetworkMode = "lan_only" | "auto" | "private" | "direct_only";
export type ProxyMode = "direct" | "system_env";
export type TrustStatus = "untrusted" | "ask_each_time" | "trusted" | "blocked";
export type VideoCodec = "auto" | "h264" | "hevc" | "av1";
export type DegradationPolicy =
  | "balanced"
  | "control_first"
  | "low_bandwidth"
  | "clarity";
export type SurfaceFormat = "nv12" | "bgra8";
export type PathKind =
  | "ipv4_direct"
  | "ipv6_direct"
  | "lan_direct"
  | "relay"
  | "unknown";
export type SessionFsmState =
  | "idle"
  | "connecting"
  | "authenticating"
  | "active"
  | "degraded"
  | "reconnecting"
  | "closed";
export type SessionRole = "none" | "host" | "controller";

export interface CodecProfile {
  codec: VideoCodec;
  profile: string;
  width: number;
  height: number;
  fps: number;
  surface: SurfaceFormat;
  hardware: boolean;
}

export interface CapabilityManifest {
  video_encode: CodecProfile[];
  video_decode: CodecProfile[];
  hdr: boolean;
}

export interface DeviceIdentity {
  endpoint_id: string;
  device_name: string;
  device_code?: string | null;
  platform: string;
  capabilities: CapabilityManifest;
  trust_status: TrustStatus;
}

export interface DisplayInfo {
  id: string;
  numeric_id: number;
  name: string;
  adapter_name: string;
  width: number;
  height: number;
  refresh_hz: number;
  x: number;
  y: number;
  rotation: "Deg0" | "Deg90" | "Deg180" | "Deg270";
  is_primary: boolean;
  scale_factor: number;
}

export interface SessionPermissions {
  view_desktop: boolean;
  control_mouse: boolean;
  control_keyboard: boolean;
  receive_audio: boolean;
  clipboard_read: boolean;
  clipboard_write: boolean;
  file_upload: boolean;
  file_download: boolean;
  switch_display: boolean;
  unattended: boolean;
}

export interface SessionSnapshot {
  state: SessionFsmState;
  role: SessionRole;
  session_id: string;
  session_epoch: number;
  peer_endpoint_id: string;
  peer_device_name: string;
  permissions: SessionPermissions;
  displays: DisplayInfo[];
  active_display_numeric_id: number;
  topology_epoch: number;
  audio_status: string;
  audio_available: boolean;
  clipboard_enabled: boolean;
  adaptive_bitrate: boolean;
  quality_preset: string;
  resolution_mode?: string;
  quality_level?: string;
  target_width?: number;
  target_height?: number;
  target_fps?: number;
  target_bitrate_kbps?: number;
  degraded?: boolean;
  low_bandwidth_mode?: boolean;
  audio_paused?: boolean;
  audio_user_enabled?: boolean;
  audio_bitrate_kbps?: number;
  file_transfer_budget_kbps?: number;
  effective_width?: number;
  effective_height?: number;
  effective_fps?: number;
  effective_bitrate_kbps?: number;
  degradation_policy?: DegradationPolicy | string;
  native_viewport_open: boolean;
  fit_mode: string;
  cas_sharpening: number;
  view_only: boolean;
  reconnect_attempt?: number;
  last_error?: string | null;
}

export interface TelemetryPoint {
  timestamp_ms: number;
  render_fps: number;
  capture_fps: number;
  rtt_ms: number;
  bitrate_kbps: number;
}

export interface TelemetrySnapshot {
  connected: boolean;
  session_id: string;
  session_epoch: number;
  path_kind: PathKind;
  path_label: string;
  selected_remote_addr: string;
  relay_url?: string | null;
  relay_traffic_ratio: number;
  rtt_ms?: number | null;
  rtt_baseline_ms?: number | null;
  rtt_p95_ms?: number | null;
  app_rtt_ms?: number | null;
  cwnd_bytes?: number;
  bandwidth_estimate_kbps?: number | null;
  degraded?: boolean;
  low_bandwidth_mode?: boolean;
  audio_paused?: boolean;
  file_transfer_budget_kbps?: number | null;
  capture_fps: number;
  encode_fps: number;
  rx_fps?: number;
  render_fps: number;
  encode_ms?: number | null;
  encode_p95_ms?: number | null;
  decode_ms?: number | null;
  decode_p95_ms?: number | null;
  render_ms?: number | null;
  send_queue_age_ms: number;
  video_queue_depth: number;
  decode_queue_depth: number;
  bitrate_kbps: number;
  packet_loss_rate: number;
  frame_loss_rate: number;
  frames_encoded: number;
  frames_decoded: number;
  frames_dropped: number;
  codec_name: string;
  hardware_accelerated: boolean;
  width: number;
  height: number;
  estimated_pipeline_latency_ms?: number | null;
  sample_window_ms: number;
  estimation_method: string;
  missing_fields: string[];
  history: TelemetryPoint[];
}

export interface ConnectionInvite {
  version: number;
  endpoint_id: string;
  relay_urls: string[];
  direct_addresses: string[];
  invite_id: string;
  invite_token: string;
  expires_in_seconds: number;
}

export interface InviteIssueResponse {
  invite: ConnectionInvite;
  compact_link: string;
  json_pretty: string;
}

export interface InviteSummary {
  invite_id: string;
  remaining_seconds: number;
  redeemed: boolean;
}

export interface LanPeer {
  endpoint_id: string;
  device_name: string;
  platform?: string;
  direct_addrs: string[];
  last_seen_ms: number;
}

export interface TrustedDeviceRow {
  endpoint_id: string;
  alias: string;
  trust_level: TrustStatus;
  favorite: boolean;
  platform: string;
  last_seen: number;
  permissions: SessionPermissions;
}

export interface PendingAuthPrompt {
  request_id: string;
  peer_endpoint_id: string;
  peer_device_name: string;
  peer_platform: string;
  auth_method: string;
  requested_preset: string;
  requested_permissions: SessionPermissions;
  created_at_unix_ms: number;
}

export interface PendingFileOfferPrompt {
  transfer_id: number;
  peer_endpoint_id: string;
  file_name: string;
  total_bytes: number;
  is_upload: boolean;
}

export interface TransferUiItem {
  transfer_id: number;
  file_name: string;
  direction: string;
  transferred_bytes: number;
  total_bytes: number;
  rate_bytes_per_sec: number;
  status: string;
  blake3_verified: boolean;
  error?: string | null;
}

export interface FileTransferRecord {
  transfer_id: string;
  peer_id: string;
  file_name: string;
  direction: string;
  total_bytes: number;
  hash: string;
  offset: number;
  status: string;
  updated_at: number;
}

export interface SessionHistoryRow {
  id: number;
  session_id: string;
  peer_id: string;
  peer_name: string;
  direction: string;
  path_kind: string;
  started_at: number;
  duration_ms: number;
  result: string;
}

export interface SecurityAuditRow {
  id: number;
  event_type: string;
  peer_id: string;
  detail: string;
  event_time: number;
}

export interface QualityProfileRow {
  id: string;
  label: string;
  width: number;
  height: number;
  fps: number;
  bitrate_kbps: number;
}

export interface RelayConfigRow {
  id: number;
  relay_url: string;
  enabled: boolean;
  profile: string;
}

export interface AppConfig {
  application: {
    name: string;
    language: string;
    auto_start: boolean;
    minimize_to_tray: boolean;
    close_to_background?: boolean;
    prevent_sleep_when_unattended?: boolean;
    wake_display_on_connect?: boolean;
    auto_check_updates: boolean;
    skipped_update_version: string;
  };
  network: {
    mode: NetworkMode;
    ipv4_enabled: boolean;
    ipv6_enabled: boolean;
    lan_discovery: boolean;
    official_discovery: boolean;
    connection_timeout_ms: number;
    reconnect_enabled: boolean;
    reconnect_window_ms: number;
    proxy_mode: ProxyMode;
    relay: {
      official_enabled: boolean;
      custom_enabled: boolean;
      custom_urls: string[];
    };
    embedded_relay?: EmbeddedRelaySettings;
    quic: {
      datagram_enabled: boolean;
      heartbeat_interval_ms: number;
    };
  };
  video: {
    codec: VideoCodec;
    resolution_mode?: string;
    quality_level?: string;
    width: number;
    height: number;
    fps: number;
    initial_fps?: number;
    initial_bitrate_kbps: number;
    max_bitrate_kbps: number;
    adaptive_bitrate: boolean;
    adaptive_resolution: boolean;
    adaptive_fps: boolean;
    b_frames: number;
    gop_seconds: number;
    capture_queue_size: number;
    video_queue_size: number;
    degradation_policy?: DegradationPolicy;
    relay_profile: {
      initial_width: number;
      initial_height: number;
      initial_bitrate_kbps: number;
      max_bitrate_kbps: number;
      initial_fps: number;
    };
  };
  audio: {
    enabled: boolean;
    microphone_enabled: boolean;
    codec: string;
    sample_rate: number;
    frame_duration_ms: number;
  };
  input: {
    mouse_enabled: boolean;
    keyboard_enabled: boolean;
    reset_on_disconnect: boolean;
  };
  clipboard: {
    enabled: boolean;
    max_text_bytes: number;
  };
  file_transfer: {
    enabled: boolean;
    require_confirmation: boolean;
    adaptive_limit: boolean;
    receive_dir: string;
  };
  security: {
    require_connection_confirmation: boolean;
    unattended_access: boolean;
    unattended_require_trusted_device?: boolean;
    invite_expiry_seconds: number;
    max_auth_attempts: number;
  };
  logging: {
    level: string;
    max_file_size_mb: number;
    max_files: number;
  };
  telemetry: {
    enabled: boolean;
    external_upload: boolean;
    sample_interval_ms: number;
  };
}

export type EmbeddedRelayAccessMode = "trusted_and_invites" | "allowlist_only" | "everyone";
export type CloudflareTunnelProtocol = "http2" | "auto" | "quic";

export interface EmbeddedRelaySettings {
  enabled: boolean;
  local_port: number;
  public_url: string;
  cloudflared_enabled: boolean;
  cloudflared_path: string;
  tunnel_protocol: CloudflareTunnelProtocol;
  access_mode: EmbeddedRelayAccessMode;
  allowlist_endpoint_ids: string[];
  auto_register_local_relay: boolean;
}

export interface EmbeddedRelayStats {
  running: boolean;
  listen_addr?: string | null;
  allowed_connects: number;
  denied_connects: number;
  active_clients: number;
}

export type CloudflaredBinarySource = "custom_path" | "managed_dir" | "system_path" | "not_found";

export interface CloudflaredBinaryInfo {
  installed: boolean;
  path?: string | null;
  version?: string | null;
  source: CloudflaredBinarySource;
}

export type CloudflaredDownloadPhase =
  | "idle"
  | "checking"
  | "downloading"
  | "verifying"
  | "ready"
  | "error";

export interface CloudflaredDownloadState {
  phase: CloudflaredDownloadPhase;
  version?: string | null;
  downloaded_bytes: number;
  total_bytes?: number | null;
  progress_percent: number;
  error?: string | null;
}

export type TunnelRuntimePhase =
  | "stopped"
  | "waiting_binary"
  | "waiting_token"
  | "starting"
  | "connected"
  | "reconnecting"
  | "error";

export interface TunnelRuntimeStatus {
  phase: TunnelRuntimePhase;
  registered_connections: number;
  restart_count: number;
  last_error?: string | null;
  last_log_hint?: string | null;
}

export interface DedicatedChannelStatus {
  enabled: boolean;
  suppressed_by_network_mode: boolean;
  local_port: number;
  public_url: string;
  cloudflared_enabled: boolean;
  tunnel_protocol: CloudflareTunnelProtocol;
  access_mode: EmbeddedRelayAccessMode;
  auto_register_local_relay: boolean;
  token_configured: boolean;
  embedded_relay: EmbeddedRelayStats;
  cloudflared_binary: CloudflaredBinaryInfo;
  tunnel: TunnelRuntimeStatus;
  download: CloudflaredDownloadState;
  last_error?: string | null;
}

export interface DedicatedChannelProbeResult {
  local_relay_ok: boolean;
  local_relay_message: string;
  public_url: string;
  public_ws_ok: boolean;
  public_status_code?: number | null;
  public_rtt_ms?: number | null;
  public_message: string;
}

export interface EffectivePolicy {
  mode: NetworkMode;
  official_discovery_active: boolean;
  lan_discovery_active: boolean;
  official_relay_active: boolean;
  custom_relay_active: boolean;
  active_custom_relays: string[];
  public_candidates_allowed: boolean;
  portmapper_enabled: boolean;
  unattended_allowed: boolean;
  notices: string[];
}

export interface NetworkDiagnostics {
  mode: string;
  endpoint_id: string;
  bound_sockets: string[];
  direct_addresses: string[];
  home_relay_url?: string | null;
  home_relay_connected: boolean;
  ipv4_available: boolean;
  ipv6_available: boolean;
  datagram_enabled: boolean;
  proxy_suspected: boolean;
  proxy_bypass_active: boolean;
  bound_physical_nic?: string | null;
  proxy_tun_names: string[];
  mdns_active: boolean;
  lan_peers_count: number;
}

export interface DiagnosticsSummary {
  identity?: DeviceIdentity | null;
  effective_policy: EffectivePolicy;
  network?: NetworkDiagnostics | null;
  dedicated_channel?: DedicatedChannelStatus | null;
  telemetry: TelemetrySnapshot;
  host_stats?: Record<string, unknown> | null;
  viewport_stats?: Record<string, unknown> | null;
}

export interface ConnectOptions {
  endpoint_id: string;
  relay_urls: string[];
  direct_addrs: string[];
  auth_method: "invite" | "password" | "unattended" | "trusted" | "interactive";
  invite_id: string;
  invite_token: string;
  password: string;
  requested_preset: "view_only" | "standard" | "full";
  requested_permissions?: SessionPermissions | null;
  preferred_codec?: string | null;
  quality_preset: string;
  resolution_mode?: string | null;
  quality_level?: string | null;
  target_width?: number | null;
  target_height?: number | null;
  target_fps?: number | null;
  target_bitrate_kbps?: number | null;
  adaptive_bitrate?: boolean | null;
  degradation_policy?: DegradationPolicy | string | null;
  reconnect_window_ms?: number | null;
  max_reconnect_attempts?: number | null;
  cas_sharpening: number;
  headless_viewport: boolean;
}

export interface SystemServiceStatus {
  installed: boolean;
  running: boolean;
  helper_connected: boolean;
  running_as_system: boolean;
  binary_matches_current: boolean;
  service_name: string;
  message: string;
}

export interface AutostartStatus {
  enabled: boolean;
  command?: string | null;
  exe_matches_current: boolean;
  minimized_arg_present: boolean;
  registry_value_name: string;
}

export interface PowerAwakeStatus {
  active: boolean;
  keep_system_awake: boolean;
  keep_display_awake: boolean;
  away_mode_active: boolean;
  execution_flags: number;
  reason: string;
}

export interface BootstrapState {
  identity?: DeviceIdentity | null;
  displays: DisplayInfo[];
  capabilities: CapabilityManifest;
  session: SessionSnapshot;
  telemetry: TelemetrySnapshot;
  config: AppConfig;
  has_host_password: boolean;
  is_elevated: boolean;
  system_service: SystemServiceStatus;
  autostart?: AutostartStatus;
  power_awake?: PowerAwakeStatus;
  close_to_background_active?: boolean;
  dedicated_channel?: DedicatedChannelStatus;
  quality_profiles: QualityProfileRow[];
  relay_configs: RelayConfigRow[];
}

export type SessionEventPayload =
  | { type: "node_started"; endpoint_id: string; device_name: string }
  | {
      type: "session_state_changed";
      state: SessionFsmState;
      role: SessionRole;
      session_id: string;
      peer_endpoint_id: string;
      peer_name: string;
      session_epoch: number;
    }
  | ({ type: "auth_prompt_requested" } & PendingAuthPrompt)
  | { type: "permissions_updated"; session_id: string; permissions: SessionPermissions }
  | { type: "path_updated"; active_path_kind: PathKind; selected_remote_addr: string }
  | { type: "audio_notice"; available: boolean; message: string }
  | ({ type: "file_offer_received" } & PendingFileOfferPrompt)
  | ({ type: "file_transfer_updated" } & TransferUiItem)
  | { type: "security_audit_logged"; event_type: string; peer_id: string; detail: string }
  | { type: "emergency_stopped"; reason: string }
  | { type: "notice"; level: string; message: string };

export type UpdatePhase =
  | "idle"
  | "checking"
  | "up_to_date"
  | "available"
  | "downloading"
  | "verifying"
  | "installing"
  | "error";

export interface AvailableUpdateInfo {
  version: string;
  tag: string;
  pub_date?: string | null;
  release_url: string;
  notes: string;
  filename: string;
  download_url: string;
  sha256: string;
  size: number;
  installer_kind: string;
}

export interface UpdateStateSnapshot {
  phase: UpdatePhase;
  current_version: string;
  installed_bundle_kind: string;
  last_checked_unix_ms?: number | null;
  available?: AvailableUpdateInfo | null;
  downloaded_bytes: number;
  total_bytes?: number | null;
  progress_percent: number;
  cached_installer_ready: boolean;
  error?: string | null;
  is_auto_prompt_suppressed: boolean;
}
