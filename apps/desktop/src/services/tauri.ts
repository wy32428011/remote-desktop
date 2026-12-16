import { invoke } from "@tauri-apps/api/core";
import type {
  AppConfig,
  AutostartStatus,
  BootstrapState,
  ConnectionInvite,
  ConnectOptions,
  DedicatedChannelProbeResult,
  DedicatedChannelStatus,
  DeviceIdentity,
  DiagnosticsSummary,
  FileTransferRecord,
  InviteIssueResponse,
  InviteSummary,
  LanPeer,
  PowerAwakeStatus,
  SecurityAuditRow,
  SessionHistoryRow,
  SessionPermissions,
  SystemServiceStatus,
  TransferUiItem,
  TrustedDeviceRow,
  TrustStatus,
  UpdateStateSnapshot,
} from "../types";

export const api = {
  getBootstrapState: () => invoke<BootstrapState>("get_bootstrap_state"),
  relaunchAsAdmin: () => invoke<void>("relaunch_as_admin"),
  getAutostartStatus: () => invoke<AutostartStatus>("get_autostart_status"),
  setAutostartEnabled: (enabled: boolean) =>
    invoke<AutostartStatus>("set_autostart_enabled", { enabled }),
  getPowerAwakeStatus: () => invoke<PowerAwakeStatus>("get_power_awake_status"),
  setPreventSleepUnattended: (enabled: boolean) =>
    invoke<PowerAwakeStatus>("set_prevent_sleep_unattended", { enabled }),
  hideToBackground: () => invoke<void>("hide_to_background"),
  quitApplication: () => invoke<void>("quit_application"),
  getSystemServiceStatus: () => invoke<SystemServiceStatus>("get_system_service_status"),
  installSystemService: () => invoke<SystemServiceStatus>("install_system_service"),
  uninstallSystemService: () => invoke<SystemServiceStatus>("uninstall_system_service"),
  sendSystemShortcut: (shortcut: number) => invoke<void>("send_system_shortcut", { shortcut }),
  getLocalAddress: () => invoke<string>("get_local_address"),
  listLanPeers: () => invoke<LanPeer[]>("list_lan_peers"),
  createInvite: (ttlSeconds?: number) =>
    invoke<InviteIssueResponse>("create_invite", { ttlSeconds }),
  parseInviteInput: (raw: string) =>
    invoke<ConnectionInvite>("parse_invite_input", { raw }),
  revokeAllInvites: () => invoke<void>("revoke_all_invites"),
  listActiveInvites: () => invoke<InviteSummary[]>("list_active_invites"),
  setHostPassword: (password: string) =>
    invoke<void>("set_host_password", { password }),
  clearHostPassword: () => invoke<void>("clear_host_password"),
  listTrustedDevices: () => invoke<TrustedDeviceRow[]>("list_trusted_devices"),
  upsertTrustedDevice: (params: {
    endpoint_id: string;
    alias: string;
    trust_level: TrustStatus;
    favorite: boolean;
    platform: string;
    permissions: SessionPermissions;
  }) =>
    invoke<void>("upsert_trusted_device", {
      endpointId: params.endpoint_id,
      alias: params.alias,
      trustLevel: params.trust_level,
      favorite: params.favorite,
      platform: params.platform,
      permissions: params.permissions,
    }),
  removeTrustedDevice: (endpointId: string) =>
    invoke<void>("remove_trusted_device", { endpointId }),
  connectPeer: (options: ConnectOptions) => invoke<void>("connect_peer", { options }),
  disconnectSession: () => invoke<void>("disconnect_session"),
  approveAuthPrompt: (requestId: string, permissions: SessionPermissions) =>
    invoke<void>("approve_auth_prompt", { requestId, permissions }),
  rejectAuthPrompt: (requestId: string, reason: string) =>
    invoke<void>("reject_auth_prompt", { requestId, reason }),
  updateActivePermissions: (permissions: SessionPermissions) =>
    invoke<void>("update_active_permissions", { permissions }),
  emergencyStop: (reason?: string) => invoke<void>("emergency_stop", { reason }),
  switchDisplay: (displayId: string, numericId: number) =>
    invoke<void>("switch_display", { displayId, numericId }),
  setQualityPreset: (presetId: string, adaptive = true, sessionId?: string | null) =>
    invoke<void>("set_quality_preset", {
      presetId,
      preset: presetId,
      adaptive,
      sessionId: sessionId ?? null,
    }),
  setSessionAudioEnabled: (enabled: boolean, sessionId?: string | null) =>
    invoke<void>("set_session_audio_enabled", {
      enabled,
      sessionId: sessionId ?? null,
    }),
  setVideoParams: (params: {
    maxWidth: number;
    maxHeight: number;
    targetFps: number;
    maxBitrateKbps: number;
    adaptive: boolean;
    resolutionMode?: string;
    qualityLevel?: string;
    degradationPolicy?: string;
  }) =>
    invoke<void>("set_video_params", {
      maxWidth: params.maxWidth,
      maxHeight: params.maxHeight,
      targetFps: params.targetFps,
      maxBitrateKbps: params.maxBitrateKbps,
      adaptive: params.adaptive,
      resolutionMode: params.resolutionMode ?? null,
      qualityLevel: params.qualityLevel ?? null,
      degradationPolicy: params.degradationPolicy ?? null,
    }),
  setViewportOptions: (fitMode: string, casSharpening: number, viewOnly: boolean) =>
    invoke<void>("set_viewport_options", { fitMode, casSharpening, viewOnly }),
  focusNativeViewport: () => invoke<void>("focus_native_viewport"),
  toggleNativeFullscreen: () => invoke<void>("toggle_native_fullscreen"),
  pickLocalFile: () => invoke<string | null>("pick_local_file"),
  saveSanitizedDiagnosticsFile: () => invoke<string | null>("save_sanitized_diagnostics_file"),
  sendFile: (filePath: string) => invoke<number>("send_file", { filePath }),
  respondIncomingFileOffer: (transferId: number, accept: boolean) =>
    invoke<void>("respond_incoming_file_offer", { transferId, accept }),
  listTransfers: () => invoke<TransferUiItem[]>("list_transfers"),
  listFileTransferHistory: (limit = 100) =>
    invoke<FileTransferRecord[]>("list_file_transfer_history", { limit }),
  listSessionHistory: (limit = 100) =>
    invoke<SessionHistoryRow[]>("list_session_history", { limit }),
  listSecurityAudit: (limit = 100) =>
    invoke<SecurityAuditRow[]>("list_security_audit", { limit }),
  getDiagnosticsSummary: () => invoke<DiagnosticsSummary>("get_diagnostics_summary"),
  exportSanitizedDiagnostics: () => invoke<string>("export_sanitized_diagnostics"),
  getConfig: () => invoke<AppConfig>("get_config"),
  updateConfig: (config: AppConfig) => invoke<AppConfig>("update_config", { config }),
  getDedicatedChannelStatus: () =>
    invoke<DedicatedChannelStatus>("get_dedicated_channel_status"),
  detectCloudflaredBinary: () =>
    invoke<DedicatedChannelStatus>("detect_cloudflared_binary"),
  downloadCloudflaredBinary: () =>
    invoke<DedicatedChannelStatus>("download_cloudflared_binary"),
  setCloudflareTunnelToken: (token: string) =>
    invoke<DedicatedChannelStatus>("set_cloudflare_tunnel_token", { token }),
  clearCloudflareTunnelToken: () =>
    invoke<DedicatedChannelStatus>("clear_cloudflare_tunnel_token"),
  testDedicatedChannel: (publicUrl?: string | null) =>
    invoke<DedicatedChannelProbeResult>("test_dedicated_channel", {
      publicUrl: publicUrl?.trim() ? publicUrl.trim() : null,
    }),
  pickCloudflaredBinary: () => invoke<string | null>("pick_cloudflared_binary"),
  resetDeviceIdentity: () => invoke<DeviceIdentity>("reset_device_identity"),
  getUpdateState: () => invoke<UpdateStateSnapshot>("get_update_state"),
  checkForUpdates: (manual = true) =>
    invoke<UpdateStateSnapshot>("check_for_updates", { manual }),
  downloadAndInstallUpdate: () => invoke<void>("download_and_install_update"),
  skipUpdateVersion: (version: string) =>
    invoke<UpdateStateSnapshot>("skip_update_version", { version }),
  openReleasePage: (url?: string) => invoke<void>("open_release_page", { url }),
};
