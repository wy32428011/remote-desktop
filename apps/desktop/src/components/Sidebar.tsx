import React, { useState } from "react";
import {
  Activity,
  ArrowUpCircle,
  EyeOff,
  FolderSync,
  History,
  Home,
  LogOut,
  MonitorDot,
  MoonStar,
  Network,
  Radio,
  Settings,
  ShieldAlert,
  ShieldCheck,
} from "lucide-react";
import { api } from "../services/tauri";
import { useAppStore } from "../stores/appStore";
import type { NavTab } from "../types";

const NAV_ITEMS: { id: NavTab; label: string; icon: React.ComponentType<{ className?: string }> }[] = [
  { id: "home", label: "主页连接", icon: Home },
  { id: "devices", label: "设备与发现", icon: Network },
  { id: "session", label: "会话控制台", icon: MonitorDot },
  { id: "files", label: "文件传输", icon: FolderSync },
  { id: "history", label: "会话历史", icon: History },
  { id: "diagnostics", label: "链路诊断", icon: Activity },
  { id: "security", label: "安全与审计", icon: ShieldCheck },
  { id: "settings", label: "系统设置", icon: Settings },
];

export const Sidebar: React.FC = () => {
  const tab = useAppStore((s) => s.tab);
  const setTab = useAppStore((s) => s.setTab);
  const identity = useAppStore((s) => s.identity);
  const config = useAppStore((s) => s.config);
  const hasHostPassword = useAppStore((s) => s.hasHostPassword);
  const powerAwake = useAppStore((s) => s.powerAwake);
  const session = useAppStore((s) => s.session);
  const telemetry = useAppStore((s) => s.telemetry);
  const updateState = useAppStore((s) => s.updateState);
  const setUpdateModalOpen = useAppStore((s) => s.setUpdateModalOpen);
  const pushToast = useAppStore((s) => s.pushToast);
  const [confirmQuit, setConfirmQuit] = useState(false);

  const unattendedActive = Boolean(config?.security.unattended_access && hasHostPassword);

  const hasAvailableUpdate = Boolean(updateState?.available);
  const isUpdating =
    updateState?.phase === "downloading" ||
    updateState?.phase === "verifying" ||
    updateState?.phase === "installing";

  const isActive =
    session?.state === "active" ||
    session?.state === "degraded" ||
    session?.state === "reconnecting";

  const isConnecting =
    session?.state === "connecting" || session?.state === "authenticating";

  const isDegradedOrReconnecting = Boolean(
    session?.state === "degraded" ||
      session?.state === "reconnecting" ||
      session?.degraded ||
      telemetry?.degraded
  );

  const shortId = identity?.endpoint_id
    ? `${identity.endpoint_id.slice(0, 8)}...${identity.endpoint_id.slice(-6)}`
    : "启动中...";

  const pathBadgeColor =
    telemetry?.path_kind === "lan_direct" ||
    telemetry?.path_kind === "ipv4_direct" ||
    telemetry?.path_kind === "ipv6_direct"
      ? "bg-emerald-500/15 text-emerald-300 border-emerald-500/30"
      : telemetry?.path_kind === "relay"
        ? "bg-amber-500/15 text-amber-300 border-amber-500/30"
        : "bg-slate-800/80 text-slate-400 border-slate-700/60";

  const handleEmergencyStop = async () => {
    try {
      await api.emergencyStop("侧边栏快捷紧急停止");
      pushToast("warn", "已触发紧急停止并释放所有远端输入");
    } catch (e) {
      pushToast("error", String(e));
    }
  };

  const handleHideToBackground = async () => {
    try {
      await api.hideToBackground();
    } catch (e) {
      pushToast("error", `隐藏至后台失败: ${String(e)}`);
    }
  };

  const handleQuitApplication = async () => {
    if ((unattendedActive || isActive) && !confirmQuit) {
      setConfirmQuit(true);
      pushToast(
        "warn",
        "当前已开启无人值守或正在会话中，再次点击「确认退出」将彻底终止后台远程连接服务"
      );
      setTimeout(() => setConfirmQuit(false), 4000);
      return;
    }
    try {
      await api.quitApplication();
    } catch (e) {
      pushToast("error", `退出失败: ${String(e)}`);
    }
  };

  return (
    <aside className="w-60 shrink-0 border-r border-slate-800/90 bg-[#0A0E16]/95 flex flex-col justify-between select-none">
      <div>
        <div className="px-4 py-4 border-b border-slate-800/80 flex items-center gap-3">
          <div className="w-9 h-9 rounded-lg bg-gradient-to-br from-cyan-400/20 to-emerald-400/20 border border-cyan-400/40 flex items-center justify-center shadow-[0_0_20px_rgba(34,211,238,0.18)]">
            <Radio className="w-5 h-5 text-cyan-300" />
          </div>
          <div className="min-w-0">
            <div className="text-sm font-semibold tracking-wide text-slate-100 truncate">
              RemoteDesktop
            </div>
            <div className="text-[11px] font-mono text-cyan-400/80 truncate">
              Iroh QUIC · v{__APP_VERSION__}
            </div>
          </div>
        </div>

        <nav className="p-2.5 space-y-1">
          {NAV_ITEMS.map((item) => {
            const Icon = item.icon;
            const active = tab === item.id;
            const showPulse = item.id === "session" && isActive;
            const showUpdateDot = item.id === "settings" && hasAvailableUpdate;
            return (
              <button
                key={item.id}
                onClick={() => setTab(item.id)}
                className={`w-full flex items-center justify-between px-3 py-2.5 rounded-lg text-sm transition-all cursor-pointer ${
                  active
                    ? "bg-cyan-500/12 text-cyan-200 border border-cyan-400/35 shadow-[inset_0_1px_0_rgba(255,255,255,0.06)]"
                    : "text-slate-400 hover:text-slate-100 hover:bg-slate-800/50 border border-transparent"
                }`}
              >
                <span className="flex items-center gap-2.5">
                  <Icon className={`w-4 h-4 ${active ? "text-cyan-300" : "text-slate-500"}`} />
                  <span className="font-medium">{item.label}</span>
                </span>
                {showPulse && (
                  <span
                    className={`w-2 h-2 rounded-full ${
                      isDegradedOrReconnecting
                        ? "bg-amber-400 shadow-[0_0_8px_#fbbf24]"
                        : "bg-emerald-400 shadow-[0_0_8px_#34d399]"
                    }`}
                  />
                )}
                {!showPulse && showUpdateDot && (
                  <span className="w-2 h-2 rounded-full bg-cyan-400 shadow-[0_0_8px_#22d3ee]" />
                )}
              </button>
            );
          })}
        </nav>
      </div>

      <div className="p-3 border-t border-slate-800/80 space-y-2.5">
        {isActive && (
          <button
            onClick={handleEmergencyStop}
            className="w-full flex items-center justify-center gap-2 px-3 py-2 rounded-lg bg-rose-500/15 hover:bg-rose-500/25 border border-rose-500/40 text-rose-200 text-xs font-semibold transition-colors cursor-pointer"
          >
            <ShieldAlert className="w-4 h-4 text-rose-400" />
            <span>紧急停止并释放输入</span>
          </button>
        )}

        {hasAvailableUpdate && updateState?.available && (
          <button
            onClick={() => setUpdateModalOpen(true)}
            className="w-full flex items-center justify-between gap-2 px-3 py-2 rounded-lg bg-cyan-500/15 hover:bg-cyan-500/25 border border-cyan-400/40 text-cyan-100 text-xs font-medium transition-colors cursor-pointer"
          >
            <span className="flex items-center gap-1.5 truncate">
              <ArrowUpCircle className="w-4 h-4 shrink-0 text-cyan-300" />
              <span className="truncate">
                {isUpdating
                  ? `更新中 ${Math.round(updateState.progress_percent || 0)}%`
                  : `新版本 v${updateState.available.version}`}
              </span>
            </span>
            <span className="text-[10px] font-mono text-cyan-300 shrink-0">查看</span>
          </button>
        )}

        <div className="rounded-lg bg-slate-900/80 border border-slate-800 px-3 py-2.5 space-y-1.5">
          <div className="flex items-center justify-between text-[11px]">
            <span className="text-slate-500 flex items-center gap-1">
              <span>节点身份</span>
              {powerAwake?.active && (
                <span
                  title={powerAwake.reason}
                  className="inline-flex items-center gap-0.5 text-[10px] text-cyan-300"
                >
                  <MoonStar className="w-3 h-3" />
                  防休眠
                </span>
              )}
            </span>
            <span className="flex items-center gap-1 text-emerald-400">
              <span className="w-1.5 h-1.5 rounded-full bg-emerald-400" />
              {unattendedActive ? "值守在线" : "在线"}
            </span>
          </div>
          <div className="font-mono text-xs text-slate-200 truncate" title={identity?.endpoint_id}>
            {shortId}
          </div>
          <div className="pt-0.5 flex items-center justify-between gap-2">
            <span
              className={`inline-flex items-center px-2 py-0.5 rounded text-[10px] font-medium border truncate ${
                session?.state === "reconnecting"
                  ? "bg-amber-500/20 text-amber-200 border-amber-400/50 animate-pulse"
                  : isConnecting
                    ? "bg-cyan-500/15 text-cyan-200 border-cyan-400/40 animate-pulse"
                    : isDegradedOrReconnecting
                      ? "bg-amber-500/15 text-amber-200 border-amber-500/40"
                      : pathBadgeColor
              }`}
            >
              {session?.state === "reconnecting"
                ? "断线自动重连中..."
                : isConnecting
                  ? "正在握手认证..."
                  : telemetry?.connected
                    ? isDegradedOrReconnecting
                      ? `${telemetry.path_label} · 弱网保护`
                      : telemetry.path_label
                    : unattendedActive
                      ? "无人值守待命"
                      : "空闲待命"}
            </span>
            {telemetry?.connected && telemetry.rtt_ms != null && (
              <span className="font-mono text-[11px] text-cyan-300">
                {telemetry.rtt_ms.toFixed(1)}ms
              </span>
            )}
          </div>
          <div className="pt-1.5 border-t border-slate-800/80 flex items-center gap-1.5">
            <button
              type="button"
              onClick={handleHideToBackground}
              title="隐藏主窗口到后台托盘持续待命（双击应用图标或点托盘可再次唤醒）"
              className="flex-1 px-2 py-1 rounded bg-slate-800/90 hover:bg-slate-700/90 border border-slate-700/70 text-[11px] text-slate-300 flex items-center justify-center gap-1 cursor-pointer"
            >
              <EyeOff className="w-3 h-3 text-cyan-400" />
              <span>后台待命</span>
            </button>
            <button
              type="button"
              onClick={handleQuitApplication}
              title="释放所有会话输入与防休眠守卫并彻底退出进程"
              className={`flex-1 px-2 py-1 rounded border text-[11px] flex items-center justify-center gap-1 cursor-pointer ${
                confirmQuit
                  ? "bg-rose-500 hover:bg-rose-400 border-rose-400 text-white font-semibold"
                  : "bg-slate-800/90 hover:bg-rose-950/60 border-slate-700/70 hover:border-rose-500/40 text-slate-300 hover:text-rose-200"
              }`}
            >
              <LogOut className="w-3 h-3" />
              <span>{confirmQuit ? "确认退出" : "完全退出"}</span>
            </button>
          </div>
        </div>
      </div>
    </aside>
  );
};
