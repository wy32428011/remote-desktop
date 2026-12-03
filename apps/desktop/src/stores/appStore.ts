import { create } from "zustand";
import { api } from "../services/tauri";
import type {
  AppConfig,
  CapabilityManifest,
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
  QualityProfileRow,
  RelayConfigRow,
  SecurityAuditRow,
  SessionHistoryRow,
  SessionSnapshot,
  TelemetrySnapshot,
  TransferUiItem,
  TrustedDeviceRow,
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
  toasts: ToastNotice[];
  pushToast: (level: ToastNotice["level"], message: string) => void;
  dismissToast: (id: number) => void;
  setTelemetry: (t: TelemetrySnapshot) => void;
  setSession: (s: SessionSnapshot) => void;
  setIdentity: (id: DeviceIdentity) => void;
  addAuthPrompt: (p: PendingAuthPrompt) => void;
  removeAuthPrompt: (requestId: string) => void;
  addFileOffer: (p: PendingFileOfferPrompt) => void;
  removeFileOffer: (transferId: number) => void;
  upsertTransfer: (item: TransferUiItem) => void;
  setActiveInvite: (inv: InviteIssueResponse | null) => void;
  loadBootstrap: () => Promise<void>;
  refreshDevices: () => Promise<void>;
  refreshHistoryAndAudit: () => Promise<void>;
  refreshTransfers: () => Promise<void>;
  refreshDiagnostics: () => Promise<void>;
  refreshSecurityLists: () => Promise<void>;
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
        qualityProfiles: boot.quality_profiles,
        relayConfigs: boot.relay_configs,
      });
    } catch (e) {
      get().pushToast("error", `初始化控制台状态失败: ${String(e)}`);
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
      });
    } catch (e) {
      get().pushToast("error", `刷新安全信息失败: ${String(e)}`);
    }
  },
}));
