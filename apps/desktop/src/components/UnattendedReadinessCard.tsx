import React, { useState } from "react";
import {
  AlertTriangle,
  Check,
  CheckCircle2,
  Copy,
  Eye,
  EyeOff,
  KeyRound,
  Lock,
  MoonStar,
  Power,
  ShieldAlert,
  ShieldCheck,
  Terminal,
} from "lucide-react";
import { api } from "../services/tauri";
import { useAppStore } from "../stores/appStore";

interface UnattendedReadinessCardProps {
  compact?: boolean;
  onRequestFocusPassword?: () => void;
}

export const UnattendedReadinessCard: React.FC<UnattendedReadinessCardProps> = ({
  compact = false,
  onRequestFocusPassword,
}) => {
  const identity = useAppStore((s) => s.identity);
  const config = useAppStore((s) => s.config);
  const hasHostPassword = useAppStore((s) => s.hasHostPassword);
  const autostart = useAppStore((s) => s.autostart);
  const powerAwake = useAppStore((s) => s.powerAwake);
  const systemService = useAppStore((s) => s.systemService);
  const closeToBackgroundActive = useAppStore((s) => s.closeToBackgroundActive);
  const loadBootstrap = useAppStore((s) => s.loadBootstrap);
  const refreshSecurityLists = useAppStore((s) => s.refreshSecurityLists);
  const refreshSystemServiceStatus = useAppStore((s) => s.refreshSystemServiceStatus);
  const toggleAutostart = useAppStore((s) => s.toggleAutostart);
  const togglePreventSleepUnattended = useAppStore((s) => s.togglePreventSleepUnattended);
  const pushToast = useAppStore((s) => s.pushToast);

  const [busyToggle, setBusyToggle] = useState<string | null>(null);
  const [copiedId, setCopiedId] = useState(false);
  const [showInlinePwdForm, setShowInlinePwdForm] = useState(false);
  const [enableAfterPwdSave, setEnableAfterPwdSave] = useState(false);
  const [inlinePassword, setInlinePassword] = useState("");
  const [showPwdText, setShowPwdText] = useState(false);

  const hasFixedId = Boolean(identity?.endpoint_id);
  const unattendedEnabled = Boolean(config?.security.unattended_access && hasHostPassword);
  const autostartReady = Boolean(
    (autostart?.enabled && autostart.exe_matches_current) ||
      (!autostart && config?.application.auto_start)
  );
  const autostartStalePath = Boolean(autostart?.enabled && !autostart.exe_matches_current);
  const preventSleepCfg = config?.application.prevent_sleep_when_unattended ?? true;
  const preventSleepReady = Boolean(preventSleepCfg);
  const serviceReady = Boolean(
    systemService?.helper_connected && systemService?.binary_matches_current
  );

  const readyCount = [
    hasFixedId,
    unattendedEnabled,
    hasHostPassword,
    autostartReady,
    preventSleepReady,
    serviceReady,
  ].filter(Boolean).length;

  const handleCopyId = async () => {
    if (!identity?.endpoint_id) return;
    await navigator.clipboard.writeText(identity.endpoint_id);
    setCopiedId(true);
    pushToast("success", "固定设备 EndpointId 已复制");
    setTimeout(() => setCopiedId(false), 1600);
  };

  const handleToggleUnattended = async () => {
    if (!config) return;
    const targetEnabled = !unattendedEnabled;
    if (targetEnabled && !hasHostPassword) {
      pushToast("warn", "已拦截：开启无人值守访问前，必须先设置本机固定连接密码（≥6位）");
      setEnableAfterPwdSave(true);
      setShowInlinePwdForm(true);
      onRequestFocusPassword?.();
      return;
    }

    setBusyToggle("unattended");
    try {
      await api.updateConfig({
        ...config,
        security: {
          ...config.security,
          unattended_access: targetEnabled,
        },
      });
      await loadBootstrap();
      await refreshSecurityLists();
      pushToast(
        targetEnabled ? "warn" : "info",
        targetEnabled
          ? "无人值守访问已开启：后台驻留与防系统休眠保护已自动联动生效"
          : "无人值守访问已关闭（恢复默认安全门禁）"
      );
    } catch (e) {
      pushToast("error", `切换无人值守开关失败: ${String(e)}`);
    } finally {
      setBusyToggle(null);
    }
  };

  const handleSaveInlinePassword = async (e: React.FormEvent) => {
    e.preventDefault();
    if (inlinePassword.trim().length < 6) {
      pushToast("warn", "固定连接密码至少需要 6 个字符");
      return;
    }
    setBusyToggle("password");
    try {
      await api.setHostPassword(inlinePassword);
      if (enableAfterPwdSave && config) {
        await api.updateConfig({
          ...config,
          security: {
            ...config.security,
            unattended_access: true,
          },
        });
      }
      setInlinePassword("");
      setShowInlinePwdForm(false);
      await loadBootstrap();
      await refreshSecurityLists();
      pushToast(
        "success",
        enableAfterPwdSave
          ? "已保存 Argon2id 固定密码并自动开启无人值守访问"
          : "已保存本机 Argon2id 固定连接密码"
      );
      setEnableAfterPwdSave(false);
    } catch (err) {
      pushToast("error", `保存密码失败: ${String(err)}`);
    } finally {
      setBusyToggle(null);
    }
  };

  const handleToggleAutostart = async () => {
    setBusyToggle("autostart");
    try {
      const next = autostartStalePath ? true : !autostartReady;
      await toggleAutostart(next);
    } finally {
      setBusyToggle(null);
    }
  };

  const handleTogglePreventSleep = async () => {
    setBusyToggle("sleep");
    try {
      await togglePreventSleepUnattended(!preventSleepCfg);
    } finally {
      setBusyToggle(null);
    }
  };

  const handleInstallService = async () => {
    setBusyToggle("service");
    try {
      const st = await api.installSystemService();
      await refreshSystemServiceStatus();
      await loadBootstrap();
      if (st.helper_connected) {
        pushToast("success", "系统权限服务已就绪（SYSTEM）：支持锁屏密码输入、UAC 与 Ctrl+Alt+Del");
      } else {
        pushToast("info", st.message || "已请求启用系统权限服务");
      }
    } catch (e) {
      pushToast("warn", String(e));
    } finally {
      setBusyToggle(null);
    }
  };

  const shortEndpoint = identity?.endpoint_id
    ? `${identity.endpoint_id.slice(0, 10)}...${identity.endpoint_id.slice(-8)}`
    : "初始化中...";

  return (
    <div className="rounded-xl bg-slate-950/75 border border-slate-800/95 p-4 space-y-3">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex items-center gap-2">
          <ShieldCheck
            className={`w-4 h-4 ${
              readyCount === 6
                ? "text-emerald-400"
                : unattendedEnabled
                  ? "text-amber-400"
                  : "text-cyan-400"
            }`}
          />
          <span className="text-xs font-semibold text-slate-100">
            无人值守全天候就绪度 ({readyCount}/6)
          </span>
        </div>
        <span
          className={`px-2 py-0.5 rounded border text-[10px] font-mono ${
            readyCount === 6
              ? "bg-emerald-500/15 border-emerald-500/40 text-emerald-200"
              : unattendedEnabled
                ? "bg-amber-500/15 border-amber-500/40 text-amber-200"
                : "bg-slate-800/90 border-slate-700 text-slate-300"
          }`}
        >
          {readyCount === 6
            ? "全天候值守完备"
            : unattendedEnabled
              ? "值守已开启 · 建议补全守护项"
              : "默认安全关闭"}
        </span>
      </div>

      {/* 未设密码拦截与内联快捷设密面板 */}
      {showInlinePwdForm && (
        <form
          onSubmit={handleSaveInlinePassword}
          className="rounded-lg bg-amber-950/35 border border-amber-500/45 p-3 space-y-2.5 text-xs"
        >
          <div className="flex items-start gap-2 text-amber-200">
            <AlertTriangle className="w-4 h-4 text-amber-400 shrink-0 mt-0.5" />
            <span>
              {enableAfterPwdSave
                ? "开启无人值守前必须设置固定连接密码（Argon2id 哈希 + DPAPI 加密保护），保存后将自动完成开启："
                : "设置本机固定连接密码（至少 6 位字符）："}
            </span>
          </div>
          <div className="flex flex-wrap items-center gap-2">
            <div className="relative flex-1 min-w-[180px]">
              <input
                autoFocus
                type={showPwdText ? "text" : "password"}
                value={inlinePassword}
                onChange={(e) => setInlinePassword(e.target.value)}
                placeholder="输入至少 6 位高强度访问密码"
                className="w-full pr-8 pl-2.5 py-1.5 rounded-lg bg-slate-950 border border-amber-500/40 text-xs text-slate-100 focus:outline-none focus:border-cyan-400"
              />
              <button
                type="button"
                onClick={() => setShowPwdText((v) => !v)}
                className="absolute right-2 top-1/2 -translate-y-1/2 text-slate-400 hover:text-slate-200 cursor-pointer"
              >
                {showPwdText ? <EyeOff className="w-3.5 h-3.5" /> : <Eye className="w-3.5 h-3.5" />}
              </button>
            </div>
            <button
              type="submit"
              disabled={busyToggle === "password"}
              className="px-3 py-1.5 rounded-lg bg-cyan-500 hover:bg-cyan-400 text-slate-950 font-semibold text-xs cursor-pointer disabled:opacity-50"
            >
              {busyToggle === "password"
                ? "保存中..."
                : enableAfterPwdSave
                  ? "保存密码并开启值守"
                  : "保存密码"}
            </button>
            <button
              type="button"
              onClick={() => {
                setShowInlinePwdForm(false);
                setEnableAfterPwdSave(false);
              }}
              className="px-2.5 py-1.5 rounded-lg bg-slate-800 hover:bg-slate-700 text-slate-300 text-xs cursor-pointer"
            >
              取消
            </button>
          </div>
        </form>
      )}

      <div className={`grid grid-cols-1 ${compact ? "gap-2" : "md:grid-cols-2 gap-2.5"} text-xs`}>
        {/* 1. 固定设备 ID */}
        <div className="rounded-lg bg-slate-900/70 border border-slate-800 px-3 py-2 flex items-center justify-between gap-2">
          <div className="min-w-0">
            <div className="flex items-center gap-1.5 text-slate-200 font-medium">
              <CheckCircle2
                className={`w-3.5 h-3.5 shrink-0 ${
                  hasFixedId ? "text-emerald-400" : "text-slate-500"
                }`}
              />
              <span>1. 固定设备 ID</span>
            </div>
            <div className="text-[11px] font-mono text-slate-400 truncate mt-0.5">
              {shortEndpoint}
            </div>
          </div>
          <button
            type="button"
            disabled={!hasFixedId}
            onClick={handleCopyId}
            className="px-2 py-1 rounded bg-slate-800 hover:bg-slate-700 border border-slate-700 text-[11px] text-slate-200 flex items-center gap-1 shrink-0 cursor-pointer disabled:opacity-50"
          >
            {copiedId ? <Check className="w-3 h-3 text-emerald-400" /> : <Copy className="w-3 h-3" />}
            <span>复制</span>
          </button>
        </div>

        {/* 2. 无人值守开关 [默认关] */}
        <div className="rounded-lg bg-slate-900/70 border border-slate-800 px-3 py-2 flex items-center justify-between gap-2">
          <div className="min-w-0">
            <div className="flex items-center gap-1.5 text-slate-200 font-medium">
              <Lock
                className={`w-3.5 h-3.5 shrink-0 ${
                  unattendedEnabled ? "text-amber-400" : "text-slate-400"
                }`}
              />
              <span>2. 无人值守开关</span>
              <span className="text-[10px] px-1.5 py-0.2 rounded bg-slate-800 text-slate-400 font-mono">
                默认关
              </span>
            </div>
            <div className="text-[11px] text-slate-400 truncate mt-0.5">
              {unattendedEnabled ? "已开启（允许口令免弹窗直连）" : "已关闭（需人工审批或一次性邀请）"}
            </div>
          </div>
          <button
            type="button"
            disabled={busyToggle === "unattended"}
            onClick={handleToggleUnattended}
            className={`px-2.5 py-1 rounded border text-[11px] font-semibold shrink-0 cursor-pointer disabled:opacity-50 ${
              unattendedEnabled
                ? "bg-amber-500/20 hover:bg-amber-500/30 border-amber-400/50 text-amber-200"
                : "bg-cyan-500/20 hover:bg-cyan-500/30 border-cyan-400/45 text-cyan-200"
            }`}
          >
            {busyToggle === "unattended" ? "处理中" : unattendedEnabled ? "已开启" : "开启"}
          </button>
        </div>

        {/* 3. 固定连接密码校验 */}
        <div className="rounded-lg bg-slate-900/70 border border-slate-800 px-3 py-2 flex items-center justify-between gap-2">
          <div className="min-w-0">
            <div className="flex items-center gap-1.5 text-slate-200 font-medium">
              <KeyRound
                className={`w-3.5 h-3.5 shrink-0 ${
                  hasHostPassword ? "text-emerald-400" : "text-amber-400"
                }`}
              />
              <span>3. 固定连接密码</span>
            </div>
            <div className="text-[11px] text-slate-400 truncate mt-0.5">
              {hasHostPassword ? "Argon2id + DPAPI 已就绪" : "未设置（开启无人值守前必填）"}
            </div>
          </div>
          <button
            type="button"
            onClick={() => {
              setEnableAfterPwdSave(false);
              setShowInlinePwdForm((v) => !v);
            }}
            className={`px-2.5 py-1 rounded border text-[11px] shrink-0 cursor-pointer ${
              hasHostPassword
                ? "bg-slate-800 hover:bg-slate-700 border-slate-700 text-slate-200"
                : "bg-amber-500/20 hover:bg-amber-500/30 border-amber-400/50 text-amber-200 font-semibold"
            }`}
          >
            {hasHostPassword ? "修改" : "设密码"}
          </button>
        </div>

        {/* 4. 开机自启开关 */}
        <div className="rounded-lg bg-slate-900/70 border border-slate-800 px-3 py-2 flex items-center justify-between gap-2">
          <div className="min-w-0">
            <div className="flex items-center gap-1.5 text-slate-200 font-medium">
              <Power
                className={`w-3.5 h-3.5 shrink-0 ${
                  autostartReady
                    ? "text-emerald-400"
                    : autostartStalePath
                      ? "text-amber-400"
                      : "text-slate-500"
                }`}
              />
              <span>4. 开机自动启动</span>
            </div>
            <div className="text-[11px] text-slate-400 truncate mt-0.5">
              {autostartReady
                ? "已启用 (--minimized 静默后台)"
                : autostartStalePath
                  ? "注册表路径已变更，点击修复"
                  : "未开启（重启登录后需手动运行）"}
            </div>
          </div>
          <button
            type="button"
            disabled={busyToggle === "autostart"}
            onClick={handleToggleAutostart}
            className={`px-2.5 py-1 rounded border text-[11px] shrink-0 cursor-pointer disabled:opacity-50 ${
              autostartReady
                ? "bg-emerald-500/15 hover:bg-emerald-500/25 border-emerald-500/40 text-emerald-200"
                : "bg-slate-800 hover:bg-slate-700 border-slate-700 text-slate-200"
            }`}
          >
            {busyToggle === "autostart"
              ? "同步中"
              : autostartStalePath
                ? "修复路径"
                : autostartReady
                  ? "已开启"
                  : "开启"}
          </button>
        </div>

        {/* 5. 防系统休眠防掉线保护 */}
        <div className="rounded-lg bg-slate-900/70 border border-slate-800 px-3 py-2 flex items-center justify-between gap-2">
          <div className="min-w-0">
            <div className="flex items-center gap-1.5 text-slate-200 font-medium">
              <MoonStar
                className={`w-3.5 h-3.5 shrink-0 ${
                  powerAwake?.active
                    ? "text-emerald-400"
                    : preventSleepReady
                      ? "text-cyan-400"
                      : "text-slate-500"
                }`}
              />
              <span>5. 防休眠防掉线保护</span>
            </div>
            <div className="text-[11px] text-slate-400 truncate mt-0.5" title={powerAwake?.reason}>
              {powerAwake?.active
                ? "守护生效中（阻止睡眠断网）"
                : preventSleepReady
                  ? "已就绪（随值守/会话自动激活）"
                  : "已关闭（空闲睡眠可能断网）"}
            </div>
          </div>
          <button
            type="button"
            disabled={busyToggle === "sleep"}
            onClick={handleTogglePreventSleep}
            className={`px-2.5 py-1 rounded border text-[11px] shrink-0 cursor-pointer disabled:opacity-50 ${
              preventSleepReady
                ? "bg-emerald-500/15 hover:bg-emerald-500/25 border-emerald-500/40 text-emerald-200"
                : "bg-slate-800 hover:bg-slate-700 border-slate-700 text-slate-300"
            }`}
          >
            {busyToggle === "sleep" ? "更新中" : preventSleepReady ? "已保护" : "开启"}
          </button>
        </div>

        {/* 6. Windows 锁屏/UAC 系统权限服务 */}
        <div className="rounded-lg bg-slate-900/70 border border-slate-800 px-3 py-2 flex items-center justify-between gap-2">
          <div className="min-w-0">
            <div className="flex items-center gap-1.5 text-slate-200 font-medium">
              {serviceReady ? (
                <ShieldCheck className="w-3.5 h-3.5 shrink-0 text-emerald-400" />
              ) : (
                <ShieldAlert className="w-3.5 h-3.5 shrink-0 text-amber-400" />
              )}
              <span>6. 锁屏/UAC 系统服务</span>
            </div>
            <div className="text-[11px] text-slate-400 truncate mt-0.5">
              {serviceReady
                ? "SYSTEM 运行中（支持锁屏密码/UAC）"
                : systemService?.installed
                  ? "服务需同步启动"
                  : "未启用（锁屏/UAC 界面将黑屏）"}
            </div>
          </div>
          <button
            type="button"
            disabled={busyToggle === "service"}
            onClick={handleInstallService}
            className={`px-2.5 py-1 rounded border text-[11px] shrink-0 cursor-pointer disabled:opacity-50 ${
              serviceReady
                ? "bg-emerald-500/15 hover:bg-emerald-500/25 border-emerald-500/40 text-emerald-200"
                : "bg-cyan-500/20 hover:bg-cyan-500/30 border-cyan-400/45 text-cyan-200 font-semibold"
            }`}
          >
            {busyToggle === "service" ? "启动中" : serviceReady ? "已就绪" : "启用"}
          </button>
        </div>
      </div>

      {!compact && (
        <div className="pt-1 flex flex-wrap items-center justify-between gap-2 text-[11px] text-slate-400 border-t border-slate-800/80">
          <span>
            窗口关闭保护：
            <strong className={closeToBackgroundActive ? "text-emerald-300 ml-1" : "text-slate-300 ml-1"}>
              {closeToBackgroundActive
                ? "已生效（点击关闭自动隐藏至后台托盘待命）"
                : "空闲未启用（开启无人值守或会话中自动激活）"}
            </strong>
          </span>
          <span className="inline-flex items-center gap-1 font-mono text-slate-400">
            <Terminal className="w-3 h-3 text-cyan-400" />
            无头服务器模式：<code className="text-cyan-300">rd-desktop.exe --headless-host</code>
          </span>
        </div>
      )}
    </div>
  );
};
