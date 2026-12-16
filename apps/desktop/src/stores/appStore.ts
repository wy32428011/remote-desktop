import { create } from "zustand";
import { api } from "../services/tauri";
import type {
  AppConfig,
  AutostartStatus,
  CapabilityManifest,
  DedicatedChannelStatus,
  DeviceIdentity,
  DiagnosticsSummary,
  DisplayInfo,
  FileTransferRecord,
  InviteIssueResponse,
  InviteSummary,
  LanPeer,
  NavTab,
  PendingAuthPrompt,
  PendingFileOfferPrompt,
  PowerAwakeStatus,
  QualityProfileRow,
  RelayConfigRow,
  SecurityAuditRow,
  SessionHistoryRow,
  SessionSnapshot,
  SystemServiceStatus,
  TelemetrySnapshot,
  TransferUiItem,
  TrustedDeviceRow,
  UpdateStateSnapshot,
} from "../types";

export interface ToastNotice {
  id: number;
  level: "info" | "success" | "warn" | "error";
  message: string;
}

interface AppStore {
  tab: NavTab;
  setTab: (tab: NavTab) => void;
  bootstrapped: boolean;
  identity: DeviceIdentity | null;
  displays: DisplayInfo[];
  capabilities: CapabilityManifest | null;
  session: SessionSnapshot | null;
  telemetry: TelemetrySnapshot | null;
  config: AppConfig | null;
  hasHostPassword: boolean;
  isElevated: boolean;
  systemService: SystemServiceStatus | null;
  autostart: AutostartStatus | null;
  powerAwake: PowerAwakeStatus | null;
  closeToBackgroundActive: boolean;
  dedicatedChannel: DedicatedChannelStatus | null;
  qualityProfiles: QualityProfileRow[];
  relayConfigs: RelayConfigRow[];
  lanPeers: LanPeer[];
  trustedDevices: TrustedDeviceRow[];
  activeInvite: InviteIssueResponse | null;
  activeInvites: InviteSummary[];
  pendingAuthPrompts: PendingAuthPrompt[];
  pendingFileOffers: PendingFileOfferPrompt[];
  transfers: TransferUiItem[];
  fileHistory: FileTransferRecord[];
  sessionHistory: SessionHistoryRow[];
  securityAudit: SecurityAuditRow[];
  diagnostics: DiagnosticsSummary | null;
  updateState: UpdateStateSnapshot | null;
  updateModalOpen: boolean;
  autoPromptedVersion: string | null;
  toasts: ToastNotice[];
  pushToast: (level: ToastNotice["level"], message: string) => void;
  dismissToast: (id: number) => void;
  setTelemetry: (t: TelemetrySnapshot) => void;
  setSession: (s: SessionSnapshot) => void;
  setIdentity: (id: DeviceIdentity) => void;
  setDedicatedChannel: (dc: DedicatedChannelStatus) => void;
  setUpdateState: (u: UpdateStateSnapshot) => void;
  setUpdateModalOpen: (open: boolean) => void;
  markAutoPromptedVersion: (version: string | null) => void;
  addAuthPrompt: (p: PendingAuthPrompt) => void;
  removeAuthPrompt: (requestId: string) => void;
  addFileOffer: (p: PendingFileOfferPrompt) => void;
  removeFileOffer: (transferId: number) => void;
  upsertTransfer: (item: TransferUiItem) => void;
  setActiveInvite: (inv: InviteIssueResponse | null) => void;
  loadBootstrap: () => Promise<void>;
  refreshDedicatedChannelStatus: () => Promise<DedicatedChannelStatus | null>;
  refreshSystemServiceStatus: () => Promise<SystemServiceStatus | null>;
  refreshGuardStates: () => Promise<void>;
  toggleAutostart: (enabled: boolean) => Promise<boolean>;
  togglePreventSleepUnattended: (enabled: boolean) => Promise<boolean>;
  refreshDevices: () => Promise<void>;
  refreshHistoryAndAudit: () => Promise<void>;
  refreshTransfers: () => Promise<void>;
  refreshDiagnostics: () => Promise<void>;
  refreshSecurityLists: () => Promise<void>;
  refreshUpdateState: () => Promise<void>;
  checkForUpdates: (manual?: boolean) => Promise<void>;
  downloadAndInstallUpdate: () => Promise<void>;
  skipUpdateVersion: (version: string) => Promise<void>;
}

let toastSeq = 1;

export const useAppStore = create<AppStore>((set, get) => ({
  tab: "home",
  setTab: (tab) => set({ tab }),
  bootstrapped: false,
  identity: null,
  displays: [],
  capabilities: null,
  session: null,
  telemetry: null,
  config: null,
  hasHostPassword: false,
  isElevated: false,
  systemService: null,
  autostart: null,
  powerAwake: null,
  closeToBackgroundActive: false,
  dedicatedChannel: null,
  qualityProfiles: [],
  relayConfigs: [],
  lanPeers: [],
  trustedDevices: [],
  activeInvite: null,
  activeInvites: [],
  pendingAuthPrompts: [],
  pendingFileOffers: [],
  transfers: [],
  fileHistory: [],
  sessionHistory: [],
  securityAudit: [],
  diagnostics: null,
  updateState: null,
  updateModalOpen: false,
  autoPromptedVersion: null,
  toasts: [],

  pushToast: (level, message) => {
    const id = toastSeq++;
    set((st) => ({ toasts: [...st.toasts.slice(-4), { id, level, message }] }));
    setTimeout(
      () => {
        get().dismissToast(id);
      },
      level === "warn" || level === "error" ? 7500 : 4500
    );
  },

  dismissToast: (id) =>
    set((st) => ({ toasts: st.toasts.filter((t) => t.id !== id) })),

  setTelemetry: (telemetry) => set({ telemetry }),
  setSession: (session) => set({ session }),
  setIdentity: (identity) => set({ identity }),
  setDedicatedChannel: (dedicatedChannel) => set({ dedicatedChannel }),
  setUpdateState: (updateState) => set({ updateState }),
  setUpdateModalOpen: (updateModalOpen) => set({ updateModalOpen }),
  markAutoPromptedVersion: (autoPromptedVersion) => set({ autoPromptedVersion }),

  addAuthPrompt: (p) =>
    set((st) => ({
      pendingAuthPrompts: st.pendingAuthPrompts.some((x) => x.request_id === p.request_id)
        ? st.pendingAuthPrompts
        : [...st.pendingAuthPrompts, p],
    })),

  removeAuthPrompt: (requestId) =>
    set((st) => ({
      pendingAuthPrompts: st.pendingAuthPrompts.filter((p) => p.request_id !== requestId),
    })),

  addFileOffer: (p) =>
    set((st) => ({
      pendingFileOffers: st.pendingFileOffers.some((x) => x.transfer_id === p.transfer_id)
        ? st.pendingFileOffers
        : [...st.pendingFileOffers, p],
    })),

  removeFileOffer: (transferId) =>
    set((st) => ({
      pendingFileOffers: st.pendingFileOffers.filter((f) => f.transfer_id !== transferId),
    })),

  upsertTransfer: (item) =>
    set((st) => {
      const idx = st.transfers.findIndex((x) => x.transfer_id === item.transfer_id);
      if (idx >= 0) {
        const next = [...st.transfers];
        next[idx] = item;
        return { transfers: next };
      }
      return { transfers: [item, ...st.transfers] };
    }),

  setActiveInvite: (activeInvite) => set({ activeInvite }),

  loadBootstrap: async () => {
    try {
      const boot = await api.getBootstrapState();
      set({
        bootstrapped: true,
        identity: boot.identity ?? null,
        displays: boot.displays,
        capabilities: boot.capabilities,
        session: boot.session,
        telemetry: boot.telemetry,
        config: boot.config,
        hasHostPassword: boot.has_host_password,
        isElevated: boot.is_elevated,
        systemService: boot.system_service,
        autostart: boot.autostart ?? null,
        powerAwake: boot.power_awake ?? null,
        closeToBackgroundActive: Boolean(boot.close_to_background_active),
        dedicatedChannel: boot.dedicated_channel ?? null,
        qualityProfiles: boot.quality_profiles,
        relayConfigs: boot.relay_configs,
      });
    } catch (e) {
      get().pushToast("error", `初始化控制台状态失败: ${String(e)}`);
    }
  },

  refreshDedicatedChannelStatus: async () => {
    try {
      const dedicatedChannel = await api.getDedicatedChannelStatus();
      set({ dedicatedChannel });
      return dedicatedChannel;
    } catch {
      return null;
    }
  },

  refreshSystemServiceStatus: async () => {
    try {
      const systemService = await api.getSystemServiceStatus();
      set({ systemService });
      return systemService;
    } catch {
      return null;
    }
  },

  refreshGuardStates: async () => {
    try {
      const [autostart, powerAwake, systemService] = await Promise.all([
        api.getAutostartStatus(),
        api.getPowerAwakeStatus(),
        api.getSystemServiceStatus(),
      ]);
      set({ autostart, powerAwake, systemService });
    } catch {
      // Ignore transient query failure
    }
  },

  toggleAutostart: async (enabled) => {
    try {
      const autostart = await api.setAutostartEnabled(enabled);
      set({ autostart });
      await get().loadBootstrap();
      get().pushToast(
        "success",
        autostart.enabled
          ? "已开启开机自启（Windows 登录时以 --minimized 静默后台启动）"
          : "已关闭 Windows 开机自动启动"
      );
      return true;
    } catch (e) {
      get().pushToast("error", `更新开机自启失败: ${String(e)}`);
      return false;
    }
  },

  togglePreventSleepUnattended: async (enabled) => {
    try {
      const powerAwake = await api.setPreventSleepUnattended(enabled);
      set({ powerAwake });
      await get().loadBootstrap();
      get().pushToast(
        "success",
        enabled
          ? "已开启无人值守防休眠保护（阻止系统空闲睡眠导致网卡断电掉线）"
          : "已关闭无人值守防休眠保护（遵循系统默认睡眠策略）"
      );
      return true;
    } catch (e) {
      get().pushToast("error", `切换防休眠策略失败: ${String(e)}`);
      return false;
    }
  },

  refreshDevices: async () => {
    try {
      const [lanPeers, trustedDevices] = await Promise.all([
        api.listLanPeers(),
        api.listTrustedDevices(),
      ]);
      set({ lanPeers, trustedDevices });
    } catch (e) {
      get().pushToast("error", `刷新设备列表失败: ${String(e)}`);
    }
  },

  refreshHistoryAndAudit: async () => {
    try {
      const [sessionHistory, securityAudit] = await Promise.all([
        api.listSessionHistory(100),
        api.listSecurityAudit(100),
      ]);
      set({ sessionHistory, securityAudit });
    } catch (e) {
      get().pushToast("error", `加载历史记录失败: ${String(e)}`);
    }
  },

  refreshTransfers: async () => {
    try {
      const [transfers, fileHistory] = await Promise.all([
        api.listTransfers(),
        api.listFileTransferHistory(100),
      ]);
      set({ transfers, fileHistory });
    } catch (e) {
      get().pushToast("error", `刷新传输列表失败: ${String(e)}`);
    }
  },

  refreshDiagnostics: async () => {
    try {
      const diagnostics = await api.getDiagnosticsSummary();
      set({ diagnostics });
    } catch (e) {
      get().pushToast("error", `获取诊断信息失败: ${String(e)}`);
    }
  },

  refreshSecurityLists: async () => {
    try {
      const [activeInvites, securityAudit, boot] = await Promise.all([
        api.listActiveInvites(),
        api.listSecurityAudit(100),
        api.getBootstrapState(),
      ]);
      set({
        activeInvites,
        securityAudit,
        hasHostPassword: boot.has_host_password,
        systemService: boot.system_service,
        autostart: boot.autostart ?? null,
        powerAwake: boot.power_awake ?? null,
        closeToBackgroundActive: Boolean(boot.close_to_background_active),
      });
    } catch (e) {
      get().pushToast("error", `刷新安全信息失败: ${String(e)}`);
    }
  },

  refreshUpdateState: async () => {
    try {
      const updateState = await api.getUpdateState();
      set({ updateState });
      if (
        updateState.phase === "available" &&
        updateState.available &&
        !updateState.is_auto_prompt_suppressed &&
        get().autoPromptedVersion !== updateState.available.version
      ) {
        set({
          autoPromptedVersion: updateState.available.version,
          updateModalOpen: true,
        });
      }
    } catch {
      // Ignore transient startup state fetch error
    }
  },

  checkForUpdates: async (manual = true) => {
    try {
      const res = await api.checkForUpdates(manual);
      set({ updateState: res });
      if (manual) {
        if (res.phase === "available" && res.available) {
          set({
            autoPromptedVersion: res.available.version,
            updateModalOpen: true,
          });
        } else if (res.phase === "up_to_date") {
          get().pushToast("success", `当前已是最新版本 (v${res.current_version})`);
        }
      }
    } catch (e) {
      if (manual) {
        get().pushToast("error", String(e));
      }
    }
  },

  downloadAndInstallUpdate: async () => {
    try {
      await api.downloadAndInstallUpdate();
    } catch (e) {
      get().pushToast("error", String(e));
    }
  },

  skipUpdateVersion: async (version) => {
    try {
      const res = await api.skipUpdateVersion(version);
      set({ updateState: res });
      await get().loadBootstrap();
      if (version.trim()) {
        set({ updateModalOpen: false });
        get().pushToast("info", `已跳过 v${version} 的自动更新弹窗`);
      } else {
        get().pushToast("success", "已清除忽略版本记录");
      }
    } catch (e) {
      get().pushToast("error", `保存忽略版本失败: ${String(e)}`);
    }
  },
}));
